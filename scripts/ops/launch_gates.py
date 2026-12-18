#!/usr/bin/env python3
"""The launch gates: one table that says whether Longhouse is ready to launch, each gate read from its own receipt.

    scripts/ops/launch-readiness.py gates [--gate ID ...] [--json]          print every gate (exit 0 only when all pass)
    scripts/ops/launch-readiness.py record GATE --passed|--failed --summary TEXT [--subject S] [--release vX.Y.Z]
                                          [--url URL] [--details-file F]   store one launch receipt
    scripts/ops/launch-readiness.py run GATE [-- ARGS...]                  run a gate's existing check and record it

Launch-ready means every gate passes at once for the current release candidate: the newest published GitHub release, a
prerelease included (drafts are not published). A gate is only ever a reader of a check that already exists; when that
check has no durable record, its run writes a launch receipt. A gate with no receipt says NEVER RUN, one whose check
does not exist says NOT BUILT and names what is missing, and unknown is never a pass. Exit status: 0 all pass, 1 something
failed, 2 nothing failed but something could not be read. The table replaces five partial gates that each said something
different (phase-gate prose, the paid-opening prose, the SHA-only `make launch-readiness`, the Launch Gate workflow and an
untouched stranger run that last passed 27 releases earlier).

Decisions: the table extends this file rather than adding another tool, and the build-alignment gate is the existing
exact-SHA check unchanged, so Cut Release keeps calling it. The README's claims set the parity bar: "every provider in
every mode" means a `gap` or `n/a` behind a claimed operation fails the gate, and the fix is to build it or narrow the
claim. The hosted stranger run must pass on two consecutive releases because one pass after 27 untested releases says
little about the next. Gates owned by other work (drills, billing, paging, export) are receipt readers on purpose. Not
goals: a dashboard, running the gates on a schedule (each producer keeps its own cadence), or gating Release and promotion
on this table (it answers "can we launch"; the rings answer "can this commit move").

Receipt writers (gate directory -> writer): hosted-stranger-run and selfhost-stranger-run -> the stranger runs;
billing-rehearsal -> the billing rehearsal (its export and close-account stages also feed leave-cleanly);
stripe-live-config -> `make stripe-live-check` (details.mode must be live); host-loss-drill and synthetic-page -> whoever
runs the drill, with `record`; deploy-calm -> Sauron's daily job (subject is the day); prove-cells, import-speed and
cold-open -> `run`; recall-eval -> `make recall-eval`. Do not write receipt JSON by hand: use `record`, or
`stranger_run.record_launch_receipt` from a control-plane script. Receipt shape (`longhouse.launch-receipt.v1`): gate,
passed, recorded_at, subject (a commit), release, summary (one line for the table), url (evidence), host, details
(free-form; a Run's stage list goes in details.stages). A receipt transcribed from a written record says so in its summary.
Write-once; the newest decides.

Each gate reuses a check that already exists (the stranger runs,
launch-readiness's build alignment, the Launch Gate and Verify Machine Upgrade workflows, the provider nightly's
receipts, `make prove`, the provider parity matrix, import-bench, the recall eval, the cold-open probe, the recovery
rehearsal, the control plane's ops alerts, Sauron's deploy-calm measure). This file only reads what they recorded, or runs them and records.

Launch receipts live in the CI receipt store (ci_receipts.py) under `<prefix>/launch/<gate>/<instance>/receipt.json`.
They are written by operator runs (a stranger run, a drill), not by a GitHub run, so they carry no run stamp and the
promotion gates never read them. A gate with no receipt says "never run"; a gate whose check does not exist yet says
"not built" and names what is missing.

Configuration: CI_RECEIPTS_S3_* (or the Infisical names LONGHOUSE_CI_RECEIPTS_S3_*), CONTROL_PLANE_ADMIN_TOKEN
(production control plane) and LONGHOUSE_CANARY_CONTROL_PLANE_ADMIN_TOKEN (canary). Whatever the environment lacks is
read from Infisical ops-infra/prod with the host's own machine identity, through the operator's reader
(LONGHOUSE_INFISICAL_GET, default ~/git/me/scripts/infisical-get.py: `<reader> KEY --project P --env E`). An input that
still cannot be read makes its gate COULD NOT READ, which is never counted as a failure or a pass.
"""

from __future__ import annotations

import argparse
import datetime as dt
import importlib.util
import json
import os
import re
import secrets
import socket
import subprocess
import sys
import urllib.error
import urllib.request
from collections.abc import Callable
from dataclasses import asdict
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Any

HERE = Path(__file__).resolve().parent
ROOT = HERE.parents[1]
sys.path.insert(0, str(HERE))
import ci_receipts  # noqa: E402

REPO = os.environ.get("GITHUB_REPOSITORY", "cipher982/longhouse")
SCHEMA = "longhouse.launch-receipt.v1"
PROVIDERS = ("claude", "codex", "cursor", "opencode", "pi", "omp", "antigravity")
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
PRODUCTION_CP = os.environ.get("PRODUCTION_CONTROL_PLANE_URL", "https://control.longhouse.ai")
CANARY_CP = os.environ.get("CANARY_CONTROL_PLANE_URL", "https://control-canary.longhouse.ai")
DOGFOOD = os.environ.get("LONGHOUSE_DOGFOOD_SUBDOMAIN", "david010")
NIGHTS = 3  # consecutive provider nightly runs every provider must pass
QUIET_DAYS = 7
# Deploy calm: Sauron's longhouse-deploy-calm records one receipt per UTC day for dogfood (minutes with a 5xx on a
# user path at Cloudflare's edge, each deploy's closed-writes window and post-reopen writer hold); the receipt passes
# when the day is under its budget. Launch needs the last CALM_DAYS complete days to pass. The day's receipt is written
# after 00:30 UTC, so before CALM_GRACE_HOUR the day before yesterday may stand in for yesterday.
CALM_DAYS = 3
CALM_GRACE_HOUR = 3
# README "What it does" and "First session": every provider launches, takes input, is interrupted and is resumed
# from Longhouse, and its timeline shows where a turn ends, its reasoning and its final answer.
CLAIMED_CONTROLS = ("launch_local", "send_input", "interrupt", "reattach", "runtime_phase")
CLAIMED_SIGNALS = ("turn.end", "message.phase", "step.thinking")
# W1 (next-phase-plan-2026-09.md) on a hosted Starter tenant, 2.15 GB Claude corpus, released engine:
# first timeline 11.3 s, recent readable 45.4 s, full import 460-500 s. The launch targets (next-phase-plan W1): first
# timeline about 11 s, recent history readable under 60 s, the full 2 GB drained under 10 min, and no 429 at all.
IMPORT_BUDGET_S = {"time_to_first_timeline_s": 11.3, "time_to_recent_readable_s": 60.0, "time_to_fully_imported_s": 600.0}
# import_bench.py in --remote-url mode runs its engine as this machine; mint the tenant's device token for it
# (canary_tenant.py mint --device-id ...) or the engine refuses the token.
IMPORT_BENCH_MACHINE_ID = "8e447278-31b2-42e2-9518-3713dc9ef6cc"
# Measured 2026-10-06 (cached title plus placeholder rows painted on click): a cold header at ~19 ms and warm opens at ~55 ms; the budget leaves
# room for a slower runner, not for the 865 ms spinner it replaced.
COLD_OPEN_BUDGET_MS = {"header": 250, "firstRow": 1500}
# The recall eval (eval/recall) against dogfood, scored on its warm pass, held here so a later change to the
# evaluator's own defaults cannot loosen launch. Floors raised 2026-12-08 after the fusion and lexical-query
# change: two runs scored recall@5 28-29/76 and 46-47/76 misses with zero errors, warm p95 0.99-1.34 s. Launch
# takes the evaluator's floors (27/76, at most 48/76 misses, p95 2.5 s); the receipt rounds to three decimals,
# hence 0.355 and 0.632.
RECALL_LAUNCH_MIN = {"recall_at_5": 0.355}
RECALL_LAUNCH_MAX = {"false_negative_rate": 0.632, "p95_s": 2.5}


# --------------------------------------------------------------------------------------------------------------------
# Launch receipts
# --------------------------------------------------------------------------------------------------------------------


def receipt_env(env: dict[str, str] | None = None) -> dict[str, str]:
    """CI_RECEIPTS_S3_* from the environment, accepting the Infisical names (LONGHOUSE_CI_RECEIPTS_S3_*) too."""
    env = dict(os.environ if env is None else env)
    for name in ("ENDPOINT", "BUCKET", "PREFIX", "ACCESS_KEY_ID", "SECRET_ACCESS_KEY", "REGION"):
        key = f"CI_RECEIPTS_S3_{name}"
        if not env.get(key) and env.get(f"LONGHOUSE_{key}"):
            env[key] = env[f"LONGHOUSE_{key}"]
    return env


class LaunchReceipts:
    """Write-once operator receipts beside the CI receipts: `<prefix>/launch/<gate>/<instance>/receipt.json`."""

    def __init__(self, store: ci_receipts.ReceiptStore) -> None:
        self.s3 = store.s3
        self.base = f"{store.prefix}/launch"
        self.bucket = getattr(store.s3, "bucket", "")

    @classmethod
    def from_environment(cls) -> LaunchReceipts:
        return cls(ci_receipts.store_from_environment(receipt_env()))

    def _gate(self, gate: str) -> str:
        if not re.fullmatch(r"[a-z0-9][a-z0-9-]*", gate):
            raise ValueError(f"bad gate id {gate!r}")
        return f"{self.base}/{gate}"

    def put(self, gate: str, body: dict[str, Any], now: dt.datetime | None = None) -> str:
        now = now or dt.datetime.now(dt.UTC)
        instance = f"{now.strftime('%Y%m%dT%H%M%SZ')}-{secrets.token_hex(3)}"
        key = f"{self._gate(gate)}/{instance}/receipt.json"
        if self.s3.get(key) is not None:
            raise ci_receipts.ReceiptError(f"launch receipt {key} already exists")
        self.s3.put(key, json.dumps(body, indent=2, sort_keys=True).encode())
        return key

    def list(self, gate: str, limit: int = 30) -> list[dict[str, Any]]:
        """Readable receipts for the gate, newest first; each carries its object key as `_key`."""
        base = self._gate(gate) + "/"
        _, prefixes = self.s3.list(base, "/")
        out: list[dict[str, Any]] = []
        for prefix in sorted(prefixes, reverse=True)[:limit]:
            key = prefix.rstrip("/") + "/receipt.json"
            raw = self.s3.get(key)
            try:
                body = json.loads(raw) if raw else None
            except ValueError:
                body = None
            if isinstance(body, dict) and body.get("schema") == SCHEMA and body.get("gate") == gate:
                out.append({**body, "_key": key})
        return out

    def link(self, receipt: dict[str, Any]) -> str:
        return str(receipt.get("url") or f"s3://{self.bucket}/{receipt.get('_key', '')}")


def make_receipt(
    gate: str,
    *,
    passed: bool,
    summary: str,
    subject: str = "",
    release: str = "",
    url: str = "",
    details: dict[str, Any] | None = None,
    now: dt.datetime | None = None,
) -> dict[str, Any]:
    now = now or dt.datetime.now(dt.UTC)
    return {
        "schema": SCHEMA,
        "gate": gate,
        "passed": bool(passed),
        "recorded_at": now.isoformat(timespec="seconds"),
        "subject": subject,
        "release": release,
        "summary": summary[:2000],
        "url": url,
        "host": socket.gethostname(),
        "details": details or {},
    }


# --------------------------------------------------------------------------------------------------------------------
# Releases and git
# --------------------------------------------------------------------------------------------------------------------


def gh_json(*args: str) -> Any:
    proc = subprocess.run(["gh", *args], capture_output=True, text=True)
    if proc.returncode != 0:
        raise RuntimeError(f"gh {' '.join(args[:2])}: {proc.stderr.strip()[:300]}")
    return json.loads(proc.stdout or "null")


def version_key(tag: str) -> tuple[int, int, int]:
    match = STABLE_TAG.match(tag)
    if not match:
        raise ValueError(tag)
    return tuple(int(part) for part in match.groups())  # type: ignore[return-value]


def stable_releases(releases: list[dict[str, Any]]) -> list[str]:
    """Published release tags, newest first: the current candidate leads, a prerelease included (launch is judged on
    what would ship next, not on what Promote Machine Release last moved to everyone). Drafts are not published."""
    tags = [r["tagName"] for r in releases if not r.get("isDraft") and STABLE_TAG.match(r.get("tagName") or "")]
    return sorted(tags, key=version_key, reverse=True)


_TAG_SHAS: dict[str, str] = {}


def tag_sha(tag: str) -> str:
    if tag not in _TAG_SHAS:
        _TAG_SHAS[tag] = str(gh_json("api", f"repos/{REPO}/commits/{tag}")["sha"])
    return _TAG_SHAS[tag]


_FETCHED = False


def contains(ancestor: str, commit: str) -> bool:
    """`commit` is `ancestor` or descends from it. An unknown commit triggers one fetch of origin main and tags."""
    global _FETCHED
    if not ancestor or not commit:
        return False
    if ancestor == commit:
        return True
    for _ in range(2):
        proc = subprocess.run(["git", "-C", str(ROOT), "merge-base", "--is-ancestor", ancestor, commit], capture_output=True)
        if proc.returncode in (0, 1):
            return proc.returncode == 0
        if _FETCHED:
            return False
        _FETCHED = True
        subprocess.run(["git", "-C", str(ROOT), "fetch", "--quiet", "--tags", "origin", "main"], capture_output=True)
    return False


def release_of(commit: str, tags: list[str], sha_of: Callable[[str], str], is_in: Callable[[str, str], bool]) -> str | None:
    """The newest published tag the commit contains: the release a run on that commit speaks for."""
    for tag in tags:  # newest first
        if is_in(sha_of(tag), commit):
            return tag
    return None


# --------------------------------------------------------------------------------------------------------------------
# Gate results
# --------------------------------------------------------------------------------------------------------------------

PASS, FAIL, NEVER, NOT_BUILT, UNREADABLE = "PASS", "FAIL", "NEVER RUN", "NOT BUILT", "COULD NOT READ"

# What the gates read from Infisical ops-infra/prod when the environment does not carry it.
SECRET_NAMES = (
    "LONGHOUSE_CI_RECEIPTS_S3_ENDPOINT",
    "LONGHOUSE_CI_RECEIPTS_S3_BUCKET",
    "LONGHOUSE_CI_RECEIPTS_S3_PREFIX",
    "LONGHOUSE_CI_RECEIPTS_S3_ACCESS_KEY_ID",
    "LONGHOUSE_CI_RECEIPTS_S3_SECRET_ACCESS_KEY",
    "CONTROL_PLANE_ADMIN_TOKEN",
    "LONGHOUSE_CANARY_CONTROL_PLANE_ADMIN_TOKEN",
)
INFISICAL_PROJECT, INFISICAL_ENV = "ops-infra", "prod"


def infisical_reader() -> list[str] | None:
    configured = os.environ.get("LONGHOUSE_INFISICAL_GET", "").strip()
    path = Path(configured).expanduser() if configured else Path.home() / "git/me/scripts/infisical-get.py"
    return [sys.executable, str(path)] if path.is_file() else None


def load_secrets(env: dict[str, str] | None = None, reader: Callable[[str], str] | None = None) -> dict[str, str]:
    """Fill each missing SECRET_NAMES entry from Infisical. Returns {name: why} for every one still missing."""
    env = os.environ if env is None else env

    def present(name: str) -> bool:
        alias = name.removeprefix("LONGHOUSE_") if name.startswith("LONGHOUSE_CI_RECEIPTS_S3_") else ""
        return bool(env.get(name) or (alias and env.get(alias)))

    missing = [name for name in SECRET_NAMES if not present(name)]
    if not missing:
        return {}
    if reader is None:
        command = infisical_reader()
        if command is None:
            return {name: "not in the environment and no Infisical reader on this host (set LONGHOUSE_INFISICAL_GET)" for name in missing}

        def reader(name: str) -> str:
            proc = subprocess.run(
                [*command, name, "--project", INFISICAL_PROJECT, "--env", INFISICAL_ENV],
                capture_output=True,
                text=True,
                timeout=60,
                check=False,
            )
            if proc.returncode != 0 or not proc.stdout.strip():
                raise RuntimeError((proc.stderr or proc.stdout).strip()[-200:] or f"exit {proc.returncode}")
            return proc.stdout.strip()

    from concurrent.futures import ThreadPoolExecutor  # noqa: PLC0415

    unread: dict[str, str] = {}

    def fetch(name: str) -> None:
        try:
            env[name] = reader(name)
        except Exception as exc:  # noqa: BLE001 - reported per name, never fatal
            unread[name] = f"Infisical {INFISICAL_PROJECT}/{INFISICAL_ENV}: {exc}"

    with ThreadPoolExecutor(max_workers=len(missing)) as pool:
        list(pool.map(fetch, missing))
    return unread


@dataclass
class Result:
    gate: str
    title: str
    status: str
    last_run: str = ""
    receipt: str = ""
    why: list[str] = field(default_factory=list)
    producer: str = ""

    @property
    def ok(self) -> bool:
        return self.status == PASS


@dataclass
class Context:
    """What every gate may need, resolved once."""

    tags: list[str]
    receipts: LaunchReceipts | None
    receipts_error: str = ""
    now: dt.datetime = field(default_factory=lambda: dt.datetime.now(dt.UTC))
    sha_of: Callable[[str], str] = tag_sha
    is_in: Callable[[str, str], bool] = contains
    host_file: Callable[[str, str], str] = lambda host, path: read_host_file(host, path)

    @property
    def current(self) -> str:
        return self.tags[0] if self.tags else ""

    def list(self, gate: str) -> list[dict[str, Any]]:
        if self.receipts is None:
            raise RuntimeError(f"launch receipts unreadable: {self.receipts_error}")
        return self.receipts.list(gate)

    def link(self, receipt: dict[str, Any]) -> str:
        return self.receipts.link(receipt) if self.receipts else str(receipt.get("url") or "")


def read_host_file(host: str, path: str) -> str:
    """A root-only status file on one of David's hosts (the backup drills' own receipts), read over ssh."""
    res = subprocess.run(
        ["ssh", "-o", "ConnectTimeout=15", "-o", "BatchMode=yes", host, f"sudo -n cat {path}"],
        capture_output=True,
        text=True,
        timeout=60,
        check=False,
    )
    if res.returncode != 0:
        raise RuntimeError(f"cannot read {host}:{path}: {(res.stderr or res.stdout).strip()[-200:]}")
    return res.stdout


def age_days(receipt: dict[str, Any], now: dt.datetime) -> float:
    try:
        at = dt.datetime.fromisoformat(str(receipt.get("recorded_at")))
    except ValueError:
        return float("inf")
    if at.tzinfo is None:  # the control plane serves naive UTC
        at = at.replace(tzinfo=dt.UTC)
    return (now - at).total_seconds() / 86400


def short_time(receipt: dict[str, Any]) -> str:
    return str(receipt.get("recorded_at") or "")[:16].replace("T", " ")


def receipt_gate(
    ctx: Context,
    gate: str,
    title: str,
    producer: str,
    *,
    max_age_days: float | None = None,
    release_bound: bool = False,
    not_built: str = "",
    check: Callable[[dict[str, Any]], list[str]] | None = None,
) -> Result:
    """The newest receipt decides; a passing one must be fresh (max_age_days) or for the current release, and pass
    `check` (the gate's own thresholds over the receipt's details) when one is given."""
    result = Result(gate, title, NEVER, producer=producer)
    receipts = ctx.list(gate)
    if not receipts:
        if not_built:
            result.status, result.why = NOT_BUILT, [not_built]
        else:
            result.why = [f"no receipt yet; record one with: {producer}"]
        return result
    newest = receipts[0]
    result.last_run, result.receipt = short_time(newest), ctx.link(newest)
    result.why = [str(newest.get("summary") or "")]
    if not newest.get("passed"):
        result.status = FAIL
        return result
    stale = []
    if max_age_days is not None and age_days(newest, ctx.now) > max_age_days:
        stale.append(f"older than {max_age_days:g} days")
    if release_bound and newest.get("release") != ctx.current:
        stale.append(f"ran on {newest.get('release') or 'an unknown release'}, the current release is {ctx.current}")
    misses = check(newest.get("details") or {}) if check else []
    result.status = FAIL if stale or misses else PASS
    result.why += [f"stale: {s}" for s in stale] + misses
    return result


# --------------------------------------------------------------------------------------------------------------------
# The gates
# --------------------------------------------------------------------------------------------------------------------


def gate_hosted_stranger(ctx: Context) -> Result:
    """A passing hosted stranger run on the current release and on the one before it."""
    gate = "hosted-stranger-run"
    producer = "cd control-plane && uv run --extra dev python scripts/ops/stranger_run.py"
    result = Result(gate, "Hosted stranger run, two consecutive releases", NEVER, producer=producer)
    receipts = ctx.list(gate)
    if not receipts:
        result.why = ["no stranger run has recorded a receipt (last pass by hand: v0.1.68, 2026-10-04)"]
        return result
    newest = receipts[0]
    result.last_run, result.receipt = short_time(newest), ctx.link(newest)
    passed_for: dict[str, dict[str, Any]] = {}
    for receipt in receipts:
        if receipt.get("passed"):
            tag = release_of(str(receipt.get("subject") or ""), ctx.tags, ctx.sha_of, ctx.is_in) or receipt.get("release")
            if tag:
                passed_for.setdefault(str(tag), receipt)
    wanted = ctx.tags[:2]
    missing = [tag for tag in wanted if tag not in passed_for]
    result.status = PASS if not missing and len(wanted) == 2 else FAIL
    result.why = [f"newest run: {'pass' if newest.get('passed') else 'FAIL'}: {newest.get('summary', '')}"]
    if missing:
        result.why.append("no passing run for " + ", ".join(missing))
    return result


def gate_selfhost_stranger(ctx: Context) -> Result:
    return receipt_gate(
        ctx,
        "selfhost-stranger-run",
        "Self-host stranger run on the current release",
        "cd control-plane && uv run --extra dev python scripts/ops/stranger_run.py --self-host",
        release_bound=True,
    )


def gate_build_alignment(ctx: Context) -> Result:
    """`make launch-readiness SHA=<release commit>`: workflows, canary, release and runtime artifacts agree."""
    result = Result(
        "build-alignment",
        f"Build alignment for {ctx.current}",
        FAIL,
        producer=f"make launch-readiness SHA=<{ctx.current} commit> ARGS='--skip-demo --accept-covering'",
    )
    readiness = load_launch_readiness()
    sha = ctx.sha_of(ctx.current)
    args = readiness.parse_args(["--sha", sha, "--skip-demo", "--accept-covering", "--release-tag", ctx.current])
    checks = readiness.run_checks(args, sha, readiness.DEFAULT_REQUIRED_WORKFLOWS)
    failing = [c for c in checks if not c.ok]
    notes: list[str] = []
    # The canary keeps moving after a release is cut; Cut Release's post-publish check already saw this release serve
    # there. A healthy canary on a descendant of the release commit still serves everything in the release.
    for check in list(failing):
        canary = re.search(r"commit=([0-9a-f]{40})", check.detail) if check.name == "live:canary" else None
        if canary and "status=healthy" in check.detail and ctx.is_in(sha, canary.group(1)):
            failing.remove(check)
            notes.append(f"live:canary: healthy on {canary.group(1)[:12]}, a descendant of the release commit")
    result.status = PASS if not failing else FAIL
    result.last_run = ctx.now.strftime("%Y-%m-%d %H:%M") + " (live)"
    result.receipt = f"{ctx.current} {sha[:12]}"
    result.why = [f"{c.name}: {c.state}: {c.detail}" for c in failing] or [f"{len(checks)} checks green", *notes]
    return result


def gate_install_upgrade(ctx: Context) -> Result:
    """Launch Gate green for the release commit, the self-update from the previous release on macOS and Linux, and a
    fresh install on each Linux distribution a newcomer is likely to have."""
    result = Result(
        "install-upgrade",
        "Install and upgrade (macOS, Ubuntu 22.04/24.04, Debian 12)",
        FAIL,
        producer=f"gh workflow run verify-machine-upgrade.yml -f to_tag={ctx.current}",
    )
    readiness = load_launch_readiness()
    sha = ctx.sha_of(ctx.current)
    why: list[str] = []
    launch_gate = readiness.check_workflows(REPO, sha, ("Launch Gate",))[0]
    if not launch_gate.ok:
        why.append(f"Launch Gate for {ctx.current}: {launch_gate.state} {launch_gate.detail}")
    else:
        result.receipt = launch_gate.detail.split()[-1]
    import promote_machine_release as pmr

    unread: list[str] = []

    try:
        store = ci_receipts.store_from_environment(receipt_env())
        upgrades = pmr.upgrade_receipts(ctx.current, sha, store=store, github=gh_json)
        why += pmr.upgrade_problems(upgrades, ctx.current, sha, pmr.release_checksums(ctx.current))
        stamps = [str(r.get("recorded_at") or "") for r in upgrades.values() if r]
        result.last_run = max(stamps)[:16].replace("T", " ") if stamps else ""
    except Exception as exc:  # noqa: BLE001 - reported as the gate's reason
        unread.append(f"upgrade receipts could not be read: {exc}")
    distros = {}
    for receipt in ctx.list("selfhost-stranger-run"):
        if receipt.get("release") == ctx.current:
            for name, cell in (receipt.get("details") or {}).get("linux_installs", {}).items():
                distros.setdefault(name, cell)
    for distro in ("ubuntu-22.04", "ubuntu-24.04", "debian-12"):
        cell = distros.get(distro)
        if cell is None:
            why.append(f"{distro}: no install of {ctx.current} recorded (the self-host stranger run installs on it)")
        elif cell != "ok":
            why.append(f"{distro}: {cell}")
    result.status = FAIL if why else (UNREADABLE if unread else PASS)
    result.why = why + unread or ["Launch Gate green, macOS and Linux upgrades passed, every distribution installed"]
    return result


def gate_provider_nightly(ctx: Context) -> Result:
    """Each provider's real-model turn passed on each of the last NIGHTS days with a completed Provider Nightly run."""
    result = Result(
        "provider-nightly",
        f"Provider nightly, {NIGHTS} nights, every provider",
        FAIL,
        producer="the Provider Nightly workflow on main, scheduled or dispatched (provider-nightly.yml, job live)",
    )
    runs = (
        gh_json(
            "run",
            "list",
            "-R",
            REPO,
            "--workflow",
            "Provider Nightly",
            "--branch",
            "main",
            "--limit",
            "40",
            "--json",
            "databaseId,status,conclusion,createdAt,url,event",
        )
        or []
    )
    # One run per UTC day, the newest that day: a nightly dispatched by hand after a fix counts for its day.
    by_day: dict[str, dict[str, Any]] = {}
    for run in runs:
        if run.get("status") == "completed" and run.get("event") in ("schedule", "workflow_dispatch"):
            by_day.setdefault(str(run["createdAt"])[:10], run)
    runs = [by_day[day] for day in sorted(by_day, reverse=True)][:NIGHTS]
    if not runs:
        result.status, result.why = (NEVER, ["no completed Provider Nightly run on main"])
        return result
    result.last_run, result.receipt = (str(runs[0]["createdAt"])[:16].replace("T", " "), str(runs[0]["url"]))
    store = ci_receipts.store_from_environment(receipt_env())
    bad: dict[str, list[str]] = {}
    for run in runs:
        instances = [r for r in store.instances("provider-nightly-live", str(run["databaseId"])) if r.run_id == int(run["databaseId"])]
        live = instances[0].json("live.json") if instances else {}
        for provider in PROVIDERS:
            outcome = live.get(provider)
            if outcome != "ok":
                missing = "no real turn in this run" + (
                    " (the nightly skips Cursor while the LONGHOUSE_CI_CURSOR_API_KEY secret is unset)" if provider == "cursor" else ""
                )
                bad.setdefault(provider, []).append(f"{str(run['createdAt'])[:10]}: {outcome or missing}")
    result.status = PASS if not bad else FAIL
    result.why = [f"{p}: {'; '.join(v)[:240]}" for p, v in bad.items()] or [f"all providers ok in {len(runs)} runs"]
    if len(runs) < NIGHTS:
        result.status = FAIL
        result.why.append(f"only {len(runs)} completed nightly runs")
    return result


PROVE_CELLS = tuple(f"{p}/helm:steer" for p in PROVIDERS) + tuple(f"{p}/console" for p in PROVIDERS)


def gate_prove_cells(ctx: Context) -> Result:
    result = receipt_gate(
        ctx,
        "prove-cells",
        "make prove: Helm steer and Console turn, every provider",
        "scripts/ops/launch-readiness.py run prove-cells",
        release_bound=True,
    )
    return result


def gate_provider_parity(ctx: Context) -> Result:
    """No `gap` in the provider parity matrix behind anything the README claims for every provider."""
    result = Result("provider-parity", "Provider parity: no gap behind a public claim", FAIL, producer="make provider-parity")
    proc = subprocess.run(
        ["uv", "run", "--quiet", "python", "../scripts/ops/provider_parity.py", "--json"],
        cwd=ROOT / "server",
        capture_output=True,
        text=True,
    )
    if proc.returncode != 0:
        result.status, result.why = UNREADABLE, [(proc.stderr or proc.stdout).strip()[-300:]]
        return result
    report = json.loads(proc.stdout)
    gaps = parity_gaps(report)
    result.last_run = ctx.now.strftime("%Y-%m-%d %H:%M") + " (live)"
    result.receipt = "schemas/managed_providers.yml"
    result.status = PASS if not gaps else FAIL
    result.why = gaps or ["no gap in " + ", ".join(CLAIMED_CONTROLS + CLAIMED_SIGNALS)]
    return result


def parity_gaps(report: dict[str, Any]) -> list[str]:
    gaps = []
    for provider in report.get("providers", []):
        controls = (report.get("control") or {}).get(provider) or {}
        for feature in CLAIMED_CONTROLS:
            disposition = (controls.get(feature) or {}).get("disposition")
            if disposition != "implemented":
                gaps.append(f"{provider} {feature}: {disposition or 'missing'}")
        for signal in CLAIMED_SIGNALS:
            cell = ((report.get("signals") or {}).get(signal) or {}).get("providers", {}).get(provider) or {}
            disposition = cell.get("disposition")
            if disposition != "implemented":
                gaps.append(f"{provider} {signal}: {disposition or 'missing'}")
    return gaps


def gate_import_speed(ctx: Context) -> Result:
    return receipt_gate(
        ctx,
        "import-speed",
        "Import speed on a Starter tenant meets W1",
        "scripts/ops/launch-readiness.py run import-speed -- --name launch --remote-url URL --token-file F --read-token-file R1"
        f" ... --read-token-file R4 --engine-bin BIN --corpus-root DIR (control-plane stranger_corpus.py --bench-bytes; F is a"
        f" token for device {IMPORT_BENCH_MACHINE_ID}, R1-R4 one each for four other devices, so the bench's reads keep their"
        f" own rate limits and its probes are not what sets recent-readable)",
        max_age_days=30,
    )


def recall_misses(details: dict[str, Any]) -> list[str]:
    """The launch thresholds over a recall-eval receipt, whatever thresholds the evaluator ran with."""

    misses = []
    if details.get("errors") != 0:
        misses.append(f"{details.get('errors')} query(s) errored on the scored pass; launch needs 0")
    cold = details.get("cold")
    if not isinstance(cold, dict) or cold.get("errors") != 0:
        misses.append("the cold pass is missing or errored; launch needs a cold pass with 0 errors")
    for key, limit in RECALL_LAUNCH_MIN.items():
        value = details.get(key)
        if not isinstance(value, (int, float)) or value < limit:
            misses.append(f"{key} {value} is below the launch floor {limit}")
    for key, limit in RECALL_LAUNCH_MAX.items():
        value = details.get(key)
        if not isinstance(value, (int, float)) or value > limit:
            misses.append(f"{key} {value} is above the launch ceiling {limit}")
    return misses


def gate_recall(ctx: Context) -> Result:
    recall = receipt_gate(ctx, "recall-eval", "Recall eval", "make recall-eval", max_age_days=14, check=recall_misses)
    cold = receipt_gate(ctx, "cold-open", "Cold-open probe", "scripts/ops/launch-readiness.py run cold-open", max_age_days=14)
    result = Result(
        "search-recall",
        "Search and recall quality, cold open in budget",
        PASS if recall.ok and cold.ok else (NEVER if recall.status == cold.status == NEVER else FAIL),
        last_run=max(recall.last_run, cold.last_run),
        receipt=recall.receipt or cold.receipt,
        producer=f"{recall.producer}; {cold.producer}",
    )
    result.why = [
        f"recall: {recall.status}: {'; '.join(w for w in recall.why if w)}",
        f"cold open: {cold.status}: {'; '.join(w for w in cold.why if w)}",
    ]
    return result


# The restore drills write their own receipts on the host that runs them; Sauron's restore_proofs job reads the same
# files with the same bounds (sauron jobs/jobs/backups/restore_proofs.py): the monthly tenant drill on cube (32 days)
# and the weekly control-plane drill on clifford (14 days).
RESTORE_DRILLS = (
    ("tenant restore drill (monthly, cube)", "cube", "/var/cache/kopia/zerg-restore-drill-last-run.json", 32),
    (
        "control-plane restore drill (weekly, clifford)",
        "clifford",
        "/var/cache/kopia-zerg/control-plane-restore-drill-last-run.json",
        14,
    ),
)


def restore_drill(ctx: Context, label: str, host: str, path: str, max_age: float) -> tuple[bool | None, str, str]:
    """(passed, finished_at, why) for one drill's own last-run receipt; passed is None when it could not be read."""
    try:
        drill = json.loads(ctx.host_file(host, path))
    except (RuntimeError, OSError, subprocess.SubprocessError, ValueError) as exc:
        return None, "", f"{label}: could not read: {exc}"
    finished = str(drill.get("finished_at") or "")
    age = age_days({"recorded_at": finished.replace("Z", "+00:00")}, ctx.now)
    ok = drill.get("result") == "success" and drill.get("integrity_check") == "ok" and age <= max_age
    marker = "marker matches" if drill.get("actual_marker") == drill.get("expected_marker") else "marker MISMATCH"
    why = f"{label}: {drill.get('result')} {finished[:16].replace('T', ' ')} ({drill.get('tenant')}, {marker})"
    if drill.get("result") == "success" and age > max_age:
        why += f"; older than {max_age:g} days"
    return ok and marker == "marker matches", finished[:16].replace("T", " "), why


def gate_backups(ctx: Context) -> Result:
    drills = [restore_drill(ctx, *drill) for drill in RESTORE_DRILLS]
    host_loss = receipt_gate(
        ctx,
        "host-loss-drill",
        "Host-loss drill",
        "after a drill by control-plane docs/runbooks/cube-is-gone.md: launch-readiness.py record host-loss-drill",
    )
    if any(passed is False for passed, _, _ in drills) or host_loss.status in (FAIL, NEVER, NOT_BUILT):
        status = FAIL
    elif any(passed is None for passed, _, _ in drills):
        status = UNREADABLE
    else:
        status = PASS if host_loss.ok else UNREADABLE
    return Result(
        "backups",
        "Backups: restore drills within their cadence, host-loss drill done",
        status,
        last_run=max([when for _, when, _ in drills] + [host_loss.last_run]),
        receipt=f"{RESTORE_DRILLS[0][1]}:{RESTORE_DRILLS[0][2]}",
        why=[why for _, _, why in drills] + [f"host loss: {host_loss.status}: {'; '.join(w for w in host_loss.why if w)}"],
        producer=f"zerg-restore-drill.timer (cube), zerg-control-plane-restore-drill.timer (clifford); {host_loss.producer}",
    )


def newest_live_stripe_check(ctx: Context) -> Result:
    """`make stripe-live-check` records every run; only a live-mode one speaks for launch."""
    gate = "stripe-live-config"
    result = Result(gate, "Live Stripe config", NEVER, producer="control-plane: make stripe-live-check (live mode)")
    live = [r for r in ctx.list(gate) if (r.get("details") or {}).get("mode", "live") == "live"]
    if not live:
        result.why = ["no live-mode run recorded; run control-plane `make stripe-live-check`"]
        return result
    newest = live[0]
    result.last_run, result.receipt, result.why = short_time(newest), ctx.link(newest), [str(newest.get("summary") or "")]
    if not newest.get("passed"):
        result.status = FAIL
    elif age_days(newest, ctx.now) > 14:
        result.status, result.why = FAIL, [*result.why, "stale: older than 14 days"]
    else:
        result.status = PASS
    return result


def gate_billing(ctx: Context) -> Result:
    rehearsal = receipt_gate(
        ctx,
        "billing-rehearsal",
        "Billing rehearsal",
        "control-plane: uv run python scripts/ops/billing_rehearsal.py (records itself)",
        max_age_days=14,
    )
    live = newest_live_stripe_check(ctx)
    status = PASS if rehearsal.ok and live.ok else (NEVER if rehearsal.status == live.status == NEVER else FAIL)
    return Result(
        "billing",
        "Billing lifecycle rehearsal within 14 days, live Stripe config",
        status,
        last_run=max(rehearsal.last_run, live.last_run),
        receipt=rehearsal.receipt or live.receipt,
        why=[
            f"rehearsal: {rehearsal.status}: {'; '.join(w for w in rehearsal.why if w)}",
            f"live config: {live.status}: {'; '.join(w for w in live.why if w)}",
        ],
        producer=f"{rehearsal.producer}; {live.producer}",
    )


LEAVE_STAGES = ("export", "close-account")


def hosted_leave_proof(ctx: Context) -> tuple[bool, str, str, str]:
    """(passed, last_run, receipt, why) for export and account deletion: a `leave-cleanly` receipt, or the billing
    rehearsal, whose last two stages export the workspace and close the account."""
    candidates = []
    for gate in ("leave-cleanly", "billing-rehearsal"):
        for receipt in ctx.list(gate):
            stages = {s[0]: s[2] for s in (receipt.get("details") or {}).get("stages") or [] if len(s) >= 3}
            proves = gate == "leave-cleanly" or all(name in stages for name in LEAVE_STAGES)
            if proves:
                ok = bool(receipt.get("passed")) if gate == "leave-cleanly" else all(stages[n] for n in LEAVE_STAGES)
                candidates.append((str(receipt.get("recorded_at")), ok, gate, receipt))
                break
    if not candidates:
        return False, "", "", "NEVER RUN: no leave-cleanly receipt and no billing rehearsal that reached export and close"
    _, ok, gate, receipt = max(candidates, key=lambda c: c[0])
    fresh = age_days(receipt, ctx.now) <= 30
    why = f"{'ok' if ok else 'FAIL'} in {gate} {short_time(receipt)}: {receipt.get('summary')}"
    if ok and not fresh:
        why += "; stale: older than 30 days"
    return ok and fresh, short_time(receipt), ctx.link(receipt), why


def gate_leaving(ctx: Context) -> Result:
    """Export, delete account and `longhouse uninstall` leave nothing. The self-host stranger run proves the uninstall;
    the billing rehearsal (or a leave-cleanly receipt) proves export and account deletion."""
    leave_ok, last_run, receipt, leave_why = hosted_leave_proof(ctx)
    uninstall = [r for r in ctx.list("selfhost-stranger-run") if r.get("release") == ctx.current]
    uninstall_ok = any((r.get("details") or {}).get("uninstall_clean") for r in uninstall)
    why = [
        f"export and account deletion: {leave_why}",
        f"uninstall on {ctx.current}: {'clean' if uninstall_ok else 'not proven by a self-host stranger run'}",
    ]
    status = PASS if leave_ok and uninstall_ok else (NEVER if not last_run and not uninstall else FAIL)
    return Result(
        "leave-cleanly",
        "Leaving cleanly: export, delete account, uninstall",
        status,
        last_run=last_run,
        receipt=receipt,
        why=why,
        producer="billing_rehearsal.py or launch-readiness.py record leave-cleanly; stranger_run.py --self-host",
    )


def gate_paging(ctx: Context) -> Result:
    return receipt_gate(
        ctx,
        "synthetic-page",
        "Paging: a synthetic tenant-down page received within 14 days",
        "after a paging drill (sauron jobs AGENTS.md, Paging): launch-readiness.py record synthetic-page",
        max_age_days=14,
    )


def gate_quiet_dogfood(ctx: Context) -> Result:
    """No warning or critical release_health (dogfood, production control plane) or release_qa (QA tenant, canary
    control plane) alert in the last QUIET_DAYS days."""
    result = Result(
        "quiet-dogfood",
        f"Quiet dogfood: no release_health/release_qa alert in {QUIET_DAYS} days",
        FAIL,
        producer="the Release workflow raises these (scripts/ops/release_health.py alert)",
    )
    sources = (
        (PRODUCTION_CP, ("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN", "CONTROL_PLANE_ADMIN_TOKEN"), "release_health"),
        (CANARY_CP, ("LONGHOUSE_CANARY_CONTROL_PLANE_ADMIN_TOKEN", "CANARY_CONTROL_PLANE_ADMIN_TOKEN"), "release_qa"),
    )
    why: list[str] = []
    unread: list[str] = []
    for base, token_names, check in sources:
        token = next((os.environ[n] for n in token_names if os.environ.get(n)), "")
        if not token:
            unread.append(f"{check}: could not read {token_names[0]}, so {base} alerts were not read")
            continue
        try:
            alerts = admin_get(base, "/api/instances/ops-alerts?limit=200", token).get("alerts", [])
        except (OSError, ValueError) as exc:  # urllib errors are OSErrors
            unread.append(f"{check}: could not read {base} alerts: {exc}")
            continue
        loud = [
            a
            for a in alerts
            if a.get("check") in ("release_health", "release_qa")
            and a.get("status") in ("warning", "critical")
            and age_days({"recorded_at": str(a.get("created_at") or "").replace("Z", "+00:00")}, ctx.now) <= QUIET_DAYS
        ]
        for alert in loud:
            why.append(f"{alert.get('created_at', '')[:16]} {alert.get('check')} {alert.get('status')}: {alert.get('title')}")
    result.last_run = ctx.now.strftime("%Y-%m-%d %H:%M") + " (live)"
    result.receipt = f"{PRODUCTION_CP}/api/instances/ops-alerts"
    result.status = FAIL if why else (UNREADABLE if unread else PASS)
    why += unread
    result.why = why or [f"no release alert since {(ctx.now - dt.timedelta(days=QUIET_DAYS)).date()}"]
    return result


def gate_deploy_calm(ctx: Context) -> Result:
    """Dogfood's last CALM_DAYS complete UTC days each under the user-visible error budget (Sauron's daily receipt).

    An error minute is a minute in which the edge served at least one 5xx on a user path (pages
    and assets; not agent ingest, beacons, health, internal or metrics routes), so it counts what
    a browser got, edge-generated 502s included. The producer pages on a non-schema deploy with
    writes closed over 30 s or 3 or more error minutes in its window, a failed or stuck deploy
    (writes closed 240 s without a reopen), and a day past 15 error minutes. The 15-minute budget
    (1% of a day) was set from the 2026-12-02..09 baseline of 19 to 68 error minutes a day, mostly
    around deploys; the background rate unrelated to deploys was 1 to 27 a day (median 8), so the
    budget leaves room for that and none for deploys. A schema deploy pages only when it fails.
    """
    gate = "deploy-calm"
    result = Result(
        gate,
        f"Deploy calm: {DOGFOOD} under the user-visible error budget, last {CALM_DAYS} days",
        NEVER,
        producer="Sauron job longhouse-deploy-calm (sauron jobs repo, jobs/longhouse_deploy_calm.py), one receipt per UTC day",
    )
    receipts = ctx.list(gate)
    if not receipts:
        result.why = ["no receipt yet; Sauron's longhouse-deploy-calm records one per UTC day after 00:30 UTC"]
        return result
    by_day: dict[str, dict[str, Any]] = {}
    for receipt in receipts:  # newest first: a re-measured day keeps its newest receipt
        by_day.setdefault(str(receipt.get("subject") or ""), receipt)
    yesterday = ctx.now.date() - dt.timedelta(days=1)
    if yesterday.isoformat() not in by_day and ctx.now.hour < CALM_GRACE_HOUR:
        yesterday -= dt.timedelta(days=1)
    days = [(yesterday - dt.timedelta(days=i)).isoformat() for i in range(CALM_DAYS)]
    newest = receipts[0]
    result.last_run, result.receipt = short_time(newest), ctx.link(newest)
    why: list[str] = []
    for day in days:
        receipt = by_day.get(day)
        if receipt is None:
            why.append(f"{day}: no receipt")
        else:
            why.append(f"{day}: {'pass' if receipt.get('passed') else 'OVER BUDGET'}: {receipt.get('summary', '')}")
    result.status = PASS if all(by_day.get(day, {}).get("passed") for day in days) else FAIL
    result.why = why
    return result


def admin_get(base: str, path: str, token: str) -> dict[str, Any]:
    request = urllib.request.Request(base + path, headers={"X-Admin-Token": token, "User-Agent": "longhouse-launch-gates/1"})
    with urllib.request.urlopen(request, timeout=30) as response:
        return json.loads(response.read().decode())


GATES: tuple[tuple[str, Callable[[Context], Result]], ...] = (
    ("hosted-stranger-run", gate_hosted_stranger),
    ("selfhost-stranger-run", gate_selfhost_stranger),
    ("build-alignment", gate_build_alignment),
    ("install-upgrade", gate_install_upgrade),
    ("provider-nightly", gate_provider_nightly),
    ("prove-cells", gate_prove_cells),
    ("provider-parity", gate_provider_parity),
    ("import-speed", gate_import_speed),
    ("search-recall", gate_recall),
    ("backups", gate_backups),
    ("billing", gate_billing),
    ("leave-cleanly", gate_leaving),
    ("paging", gate_paging),
    ("quiet-dogfood", gate_quiet_dogfood),
    ("deploy-calm", gate_deploy_calm),
)


def load_launch_readiness():
    if "launch_readiness" not in sys.modules:
        spec = importlib.util.spec_from_file_location("launch_readiness", HERE / "launch-readiness.py")
        assert spec and spec.loader
        module = importlib.util.module_from_spec(spec)
        sys.modules["launch_readiness"] = module
        spec.loader.exec_module(module)
    return sys.modules["launch_readiness"]


def evaluate(ctx: Context, only: list[str] | None = None) -> list[Result]:
    results = []
    for gate_id, check in GATES:
        if only and gate_id not in only:
            continue
        try:
            results.append(check(ctx))
        except Exception as exc:  # noqa: BLE001 - one unreadable gate must not hide the others
            results.append(Result(gate_id, gate_id, UNREADABLE, why=[f"{type(exc).__name__}: {exc}"[:400]]))
    return results


def print_table(results: list[Result], current: str) -> None:
    print(f"Launch gates for {current or '<no published release>'}")
    width = max(len(r.gate) for r in results)
    for r in results:
        print(f"{r.status:<14}  {r.gate:<{width}}  {r.last_run or '-':<22}  {r.receipt or '-'}")
        print(f"{'':<14}  {r.title}")
        for line in r.why:
            # A reason can carry a whole log (the upgrade check does); the receipt URL holds the rest.
            head = line.strip().splitlines()[0] if line.strip() else ""
            if head:
                print(f"{'':<16}- {head[:300]}")
    passed = sum(r.ok for r in results)
    unread = sum(r.status == UNREADABLE for r in results)
    print(f"{passed}/{len(results)} gates pass" + (f"; {unread} could not be read (not counted as failures)" if unread else ""))


def context() -> Context:
    releases = (
        gh_json("release", "list", "-R", REPO, "--exclude-drafts", "--limit", "30", "--json", "tagName,isPrerelease,isDraft,publishedAt")
        or []
    )
    try:
        receipts, error = LaunchReceipts.from_environment(), ""
    except ci_receipts.ReceiptError as exc:
        receipts, error = (None, f"{exc} (Infisical ops-infra/prod LONGHOUSE_CI_RECEIPTS_S3_*)")
    return Context(tags=stable_releases(releases), receipts=receipts, receipts_error=error)


# --------------------------------------------------------------------------------------------------------------------
# Producers: run an existing check and record what it said
# --------------------------------------------------------------------------------------------------------------------


def parse_prove(output: str) -> dict[str, str]:
    """`PASS|FAIL <cell> <seconds> <evidence or reason>` lines from scripts/ops/prove.py."""
    cells = {}
    for line in output.splitlines():
        match = re.match(r"^(PASS|FAIL)\s+(\S+)\s+(.*)$", line.strip())
        if match:
            cells[match.group(2)] = "ok" if match.group(1) == "PASS" else (match.group(3).strip() or "failed")[:200]
    return cells


def run_prove_cells(ctx: Context, extra: list[str]) -> dict[str, Any]:
    """Every provider's Helm steer and Console turn on the release commit. prove.py refuses a whole run when one cell
    cannot run, so the cells run one provider at a time and a refusal fails only that provider's cells."""
    sha = ctx.sha_of(ctx.current)
    cells: dict[str, str] = {}
    clean = True
    for provider in PROVIDERS:
        wanted = [c for c in PROVE_CELLS if c.startswith(provider + "/")]
        proc = subprocess.run(
            [sys.executable, str(HERE / "prove.py"), "--cells", " ".join(wanted), "--sha", sha, *extra],
            cwd=ROOT,
            capture_output=True,
            text=True,
        )
        sys.stdout.write(proc.stdout)
        sys.stderr.write(proc.stderr[-2000:])
        clean = clean and "DIRTY" not in proc.stdout
        found = parse_prove(proc.stdout)
        for cell in wanted:
            cells[cell] = found.get(cell) or f"no result (prove exit {proc.returncode})"
    failed = {c: v for c, v in cells.items() if v != "ok"}
    passed = not failed and clean
    summary = f"{len(cells) - len(failed)}/{len(cells)} cells pass on {ctx.current}" + (
        ": " + "; ".join(f"{c}: {v[:120]}" for c, v in failed.items()) if failed else ""
    )
    if not clean:
        summary += "; a proof run left processes or scratch behind (DIRTY)"
    return make_receipt(
        "prove-cells",
        passed=passed,
        summary=summary,
        subject=sha,
        release=ctx.current,
        url=f"/tmp/agents/prove on {socket.gethostname()}",
        details={"cells": cells},
    )


def run_import_speed(ctx: Context, extra: list[str]) -> dict[str, Any]:
    proc = subprocess.run([sys.executable, str(ROOT / "scripts/qa/import_bench.py"), *extra], cwd=ROOT, capture_output=True, text=True)
    sys.stderr.write(proc.stderr[-4000:])
    try:
        bench = json.loads(proc.stdout.strip().splitlines()[-1])
    except (ValueError, IndexError):
        bench = {"status": "unreadable", "error": proc.stdout[-500:]}
    over = [
        f"{k}={bench.get(k)} s > {v} s" for k, v in IMPORT_BUDGET_S.items() if not isinstance(bench.get(k), (int, float)) or bench[k] > v
    ]
    log_counts = bench.get("engine_log_counts") or {}
    pushed_back = {k: log_counts.get(k) for k in ("429", "typed_backpressure") if log_counts.get(k)}
    if pushed_back:
        over.append(f"backpressure seen: {pushed_back}")
    passed = bench.get("status") == "ok" and not over
    if bench.get("error"):
        over.insert(0, f"bench error: {bench['error']}")
    summary = ("within W1: " if passed else "misses W1: ") + (", ".join(over) or ", ".join(f"{k}={bench.get(k)}" for k in IMPORT_BUDGET_S))
    return make_receipt("import-speed", passed=passed, summary=summary, release=ctx.current, details=bench)


def run_cold_open(ctx: Context, extra: list[str]) -> dict[str, Any]:
    out = Path(f"/tmp/agents/cold-open/launch-{dt.datetime.now(dt.UTC):%Y%m%dT%H%M%S}.json")
    deps = subprocess.run(["make", "ensure-js-deps"], cwd=ROOT, capture_output=True, text=True)  # the probe builds web/
    if deps.returncode != 0:
        sys.stderr.write(deps.stdout[-2000:] + deps.stderr[-2000:])
    proc = subprocess.run(
        ["bunx", "tsx", "scripts/qa/cold-open-probe.ts", "--no-webgl", f"--out={out}", *extra], cwd=ROOT, capture_output=True, text=True
    )
    sys.stdout.write(proc.stdout[-3000:])
    try:
        probe = json.loads(out.read_text())
    except (OSError, ValueError):
        probe = {}
    cold = probe.get("cold") or {}
    over = [
        f"cold {k} {cold.get(k)} ms > {v} ms"
        for k, v in COLD_OPEN_BUDGET_MS.items()
        if not isinstance(cold.get(k), (int, float)) or cold[k] > v
    ]
    passed = proc.returncode == 0 and bool(cold) and not over
    summary = ", ".join(over) if over else f"cold median header {cold.get('header')} ms, first row {cold.get('firstRow')} ms"
    if not cold:
        summary = f"the probe produced no result (exit {proc.returncode}): {(proc.stderr or proc.stdout).strip()[-300:]}"
    return make_receipt(
        "cold-open",
        passed=passed,
        summary=summary,
        subject=git_head(),
        release=ctx.current,
        url=str(out),
        details={"cold": cold, "warm": probe.get("warm"), "params": probe.get("params")},
    )


def run_recall_eval(ctx: Context, extra: list[str]) -> dict[str, Any]:
    """eval/recall/run_eval.py against the serving commit of LONGHOUSE_EVAL_URL (dogfood by default); its own
    thresholds are the gate."""
    base = os.environ.get("LONGHOUSE_EVAL_URL", f"https://{DOGFOOD}.longhouse.ai").rstrip("/")
    with urllib.request.urlopen(
        urllib.request.Request(base + "/api/health", headers={"User-Agent": "longhouse-launch-gates/1"}), timeout=30
    ) as response:
        serving = str((json.loads(response.read().decode()).get("build") or {}).get("commit") or "")
    proc = subprocess.run(
        [
            sys.executable,
            str(ROOT / "eval/recall/run_eval.py"),
            "--strategy",
            "auto",
            "--warmup",
            "--json",
            "--expected-sha",
            serving,
            *extra,
        ],
        cwd=ROOT,
        capture_output=True,
        text=True,
    )
    sys.stderr.write(proc.stderr[-3000:])
    try:
        report = json.loads(proc.stdout)
    except ValueError:
        report = {"gate_failures": [proc.stdout.strip()[-400:] or "no output"]}
    metrics = {
        k: report.get(k)
        for k in (
            "false_negative_rate",
            "recall_at_5",
            "recall_at_10",
            "p50_s",
            "p95_s",
            "errors",
            "cold",
            "by_category_at_10",
            "gate_failures",
        )
    }
    metrics["query_set_sha256"] = (report.get("metadata") or {}).get("query_set_sha256")
    summary = f"false negatives {metrics['false_negative_rate']}, recall@5 {metrics['recall_at_5']}, p95 {metrics['p95_s']} s" + (
        f"; {'; '.join(map(str, metrics['gate_failures']))}" if metrics.get("gate_failures") else ""
    )
    return make_receipt(
        "recall-eval", passed=proc.returncode == 0, summary=summary, subject=serving, release=ctx.current, url=base, details=metrics
    )


def git_head() -> str:
    return subprocess.run(["git", "-C", str(ROOT), "rev-parse", "HEAD"], capture_output=True, text=True).stdout.strip()


PRODUCERS: dict[str, Callable[[Context, list[str]], dict[str, Any]]] = {
    "prove-cells": run_prove_cells,
    "import-speed": run_import_speed,
    "cold-open": run_cold_open,
    "recall-eval": run_recall_eval,
}


# --------------------------------------------------------------------------------------------------------------------
# CLI
# --------------------------------------------------------------------------------------------------------------------


def main(argv: list[str]) -> int:
    parser = argparse.ArgumentParser(prog="launch-readiness.py", description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    gates = sub.add_parser("gates", help="print every launch gate")
    gates.add_argument("--gate", action="append", help="only this gate (repeatable)")
    gates.add_argument("--json", action="store_true")
    record = sub.add_parser("record", help="store one launch receipt")
    record.add_argument("gate")
    verdict = record.add_mutually_exclusive_group(required=True)
    verdict.add_argument("--passed", action="store_true")
    verdict.add_argument("--failed", action="store_true")
    record.add_argument("--summary", required=True)
    record.add_argument("--subject", default="")
    record.add_argument("--release", default="")
    record.add_argument("--url", default="")
    record.add_argument("--details-file", type=Path)
    funnel = sub.add_parser("funnel", help="newcomer funnel: time per stage against its target, from the stranger runs")
    funnel.add_argument("--runs", type=int, default=10, help="how many of the newest runs per path to read")
    funnel.add_argument("--json", action="store_true")
    run = sub.add_parser("run", help="run a gate's existing check and record it")
    run.add_argument("gate", choices=sorted(PRODUCERS))
    run.add_argument("extra", nargs=argparse.REMAINDER)
    args = parser.parse_args(argv)
    unread_secrets = load_secrets()
    for name, why in sorted(unread_secrets.items()):
        print(f"could not read {name}: {why}", file=sys.stderr)

    if args.command == "record":
        details = json.loads(args.details_file.read_text()) if args.details_file else {}
        body = make_receipt(
            args.gate, passed=args.passed, summary=args.summary, subject=args.subject, release=args.release, url=args.url, details=details
        )
        key = LaunchReceipts.from_environment().put(args.gate, body)
        print(json.dumps({"recorded": key, "passed": body["passed"]}))
        return 0

    if args.command == "funnel":
        import newcomer_funnel  # noqa: PLC0415

        receipts = LaunchReceipts.from_environment()
        summaries = [newcomer_funnel.summarize(path, receipts.list(path.gate), args.runs) for path in newcomer_funnel.PATHS]
        print(json.dumps(summaries, indent=2) if args.json else newcomer_funnel.render(summaries))
        return 0

    ctx = context()
    if args.command == "run":
        extra = [a for a in args.extra if a != "--"]
        body = PRODUCERS[args.gate](ctx, extra)
        if ctx.receipts is None:
            print(json.dumps(body, indent=2))
            print(f"not recorded: {ctx.receipts_error}", file=sys.stderr)
            return 1
        key = ctx.receipts.put(args.gate, body)
        print(json.dumps({"recorded": key, "passed": body["passed"], "summary": body["summary"]}))
        return 0 if body["passed"] else 1

    results = evaluate(ctx, args.gate)
    if args.json:
        print(
            json.dumps(
                {
                    "release": ctx.current,
                    "ok": all(r.ok for r in results),
                    "could_not_read": sorted(unread_secrets),
                    "gates": [asdict(r) | {"ok": r.ok} for r in results],
                },
                indent=2,
            )
        )
    else:
        print_table(results, ctx.current)
    if results and all(r.ok for r in results):
        return 0
    return 2 if all(r.ok or r.status == UNREADABLE for r in results) else 1


if __name__ == "__main__":
    sys.exit(main(sys.argv[1:]))
