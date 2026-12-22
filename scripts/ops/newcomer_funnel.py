"""The newcomer funnel: each stage a new person goes through, a time target for it, and what the stranger runs measured.

Shown by `launch-readiness.py funnel` (`make funnel`); tests are scripts/tests/newcomer-funnel.test.py.

Targets live here, beside the step mapping, so the report and the target cannot drift. Only passing runs give times; a
failed run counts at the stage where it stopped, which for a robot is the drop-off. A person's end-to-end target is 15
minutes to the second value moment (own history seen, then an agent steered from the phone), checked by watching real
testers, not here. Design rule behind the stages: value before decisions. Every question asked before the history appears
(address, payment, import scope) costs people, so the question moves later or goes away. The one that stays is which
projects may sync: Longhouse.app shows and searches them locally first, and asks once there is somewhere to send them.

Stages in order: find Longhouse (no robot), sign up, get a Longhouse, connect a computer, see your history (value 1),
steer from the phone (value 2), come back on a later day (real testers only), pay (paid path only), leave. What a newcomer
needs at the edges, which the stranger runs do not cover: a verification mail that can be resent from anywhere; resuming a
signup left during provisioning; plain words when there is no capacity; saying so on the connect page for an unsupported
machine (Windows without WSL, Intel Mac, Alpine); a background agent that works through a corporate proxy; telling the
person what to install when no agent CLI exists; signing in a signed-out agent CLI from the web; newest-first import when
history exceeds the plan; a warning before secrets in old history are imported; distinct names for two machines with one
hostname; saying a sleeping machine is asleep and what happens to the message; a usable phone path without TestFlight;
a way to keep working a session started with plain `claude`; connecting a headless server without a browser; and leaving
with nothing left behind and the data exportable.

The stranger runs (control-plane scripts/ops/stranger_run.py and stranger_selfhost.py) record each of their steps'
seconds in a launch receipt. A funnel stage is the sum of the steps a person goes through in it; steps that only set up
the test (a VM boot, a corpus copy) are left out. These are robot times: a floor, not what a person takes, because a
robot does not read, hesitate or switch windows. A person's own times come from the tester funnel
(control-plane `make tester-funnel`).
"""

from __future__ import annotations

import statistics
from dataclasses import dataclass
from typing import Any


@dataclass(frozen=True)
class Stage:
    name: str
    person: str  # what the person does in this stage
    target_seconds: float
    steps: tuple[str, ...]  # the stranger run's step names, summed


@dataclass(frozen=True)
class Path:
    gate: str  # the launch receipt gate its runs record under
    title: str
    stages: tuple[Stage, ...]


# Targets set 2026-12-10 for the robot path. The whole hosted path's target is 7 minutes from the signup page to an
# agent answering an instruction sent from a phone.
HOSTED = Path(
    gate="hosted-stranger-run",
    title="Hosted: signup page to a steered agent",
    stages=(
        Stage(
            "Sign up",
            "create an account, open the verification email",
            60,
            ("signup", "email-verify"),
        ),
        Stage(
            "Get a Longhouse",
            "choose an address, launch it free, wait for it to start",
            60,
            # "checkout" is the pay-first step of runs before signup opened (2026-12-10).
            ("choose-subdomain", "launch", "checkout", "provisioning", "tenant-first-screen"),
        ),
        Stage(
            "Connect a computer",
            "copy the command, run it, finish the Mac app, approve the machine",
            120,
            (
                "first-screen-command",
                "install-and-connect",
                "app-first-run",
                "approve-in-browser",
                "app-status",
                "select-history-scope",
            ),
        ),
        Stage(
            "See your history",
            "history imports; find an old session by searching",
            120,
            ("import", "find-old-session"),
        ),
        Stage(
            "Steer from the phone",
            "start a session from the web, send it an instruction from a phone",
            60,
            ("launch-helm", "steer-from-phone"),
        ),
    ),
)

SELF_HOST = Path(
    gate="selfhost-stranger-run",
    title="Self-host: install to a steered agent",
    stages=(
        Stage(
            "Run a Runtime Host",
            "install and start longhouse-server, sign in",
            120,
            ("runtime-host", "owner-signs-in"),
        ),
        Stage(
            "Connect a Mac",
            "run the installer, approve the Mac",
            60,
            ("mac-install", "mac-connect"),
        ),
        # The run connects up to three headless Linux boxes and lets each `longhouse auth` wait 60 s for a browser
        # before it follows the printed alternative, so this stage measures that wait, not a person's time.
        Stage(
            "Connect Linux servers",
            "install on each server, connect it without a browser",
            120,
            ("linux-install", "linux-connect"),
        ),
        Stage(
            "See your history",
            "history imports; find an old session by searching",
            120,
            ("import", "search"),
        ),
        Stage(
            "Steer a session",
            "start a session from the web, steer it and a terminal session from a phone",
            60,
            (
                "launch-from-web",
                "launch-helm",
                "steer-from-phone",
                "helm-in-terminal",
                "steer-helm-from-phone",
            ),
        ),
        Stage(
            "Leave",
            "uninstall from every machine; nothing is left running",
            60,
            ("uninstall",),
        ),
    ),
)

PATHS = (HOSTED, SELF_HOST)

# Stages no robot measures yet, and where their numbers come from.
UNMEASURED = (
    (
        "Find Longhouse",
        "stage 0 is measured by Umami page views on longhouse.ai",
    ),
    (
        "Get the iPhone app",
        "the run steers from a phone-sized browser; installing TestFlight and the app is not timed",
    ),
    (
        "Come back on day 2 and day 7",
        "real testers only: control-plane `make tester-funnel`",
    ),
)


def steps_of(receipt: dict[str, Any]) -> list[tuple[str, float, bool]]:
    """The run's steps in order: (name, seconds, ok). Receipts store them as [name, seconds, ok] lists."""
    details = receipt.get("details")
    rows = details.get("stages") if isinstance(details, dict) else None
    out = []
    for row in rows or []:
        if isinstance(row, (list, tuple)) and len(row) >= 2 and isinstance(row[1], (int, float)):
            out.append((str(row[0]), float(row[1]), bool(row[2]) if len(row) > 2 else True))
    return out


def stage_seconds(stage: Stage, steps: dict[str, float]) -> float | None:
    """The stage's time in one run, or None when the run has none of its steps (an older run did not have it)."""
    present = [steps[name] for name in stage.steps if name in steps]
    return round(sum(present), 1) if present else None


def stopped_at(path: Path, steps: list[tuple[str, float, bool]]) -> str:
    """The funnel stage where a failed run stopped: the stage of its first failed step, else of its last step."""
    failed = next((name for name, _, ok in steps if not ok), None)
    last = failed or (steps[-1][0] if steps else "")
    for stage in path.stages:
        if last in stage.steps:
            return stage.name
    return f"setup ({last or 'no steps'})"


def summarize(path: Path, receipts: list[dict[str, Any]], runs: int = 10) -> dict[str, Any]:
    """Per stage: the target, the newest passing run, the median and the slowest of up to `runs` passing runs, and
    the slowest step of the newest one. Failed runs give no times; they count where they stopped."""
    receipts = receipts[:runs]
    passing = [r for r in receipts if r.get("passed")]
    failing = [r for r in receipts if not r.get("passed")]
    stages = []
    for stage in path.stages:
        times = [t for t in (stage_seconds(stage, {n: s for n, s, _ in steps_of(r)}) for r in passing) if t is not None]
        newest = {n: s for n, s, _ in steps_of(passing[0])} if passing else {}
        slowest_step = max(
            ((n, newest[n]) for n in stage.steps if n in newest),
            key=lambda item: item[1],
            default=None,
        )
        stages.append(
            {
                "stage": stage.name,
                "person": stage.person,
                "target_seconds": stage.target_seconds,
                "newest_seconds": stage_seconds(stage, newest) if passing else None,
                "median_seconds": round(statistics.median(times), 1) if times else None,
                "slowest_seconds": max(times) if times else None,
                "slowest_step": {"step": slowest_step[0], "seconds": slowest_step[1]} if slowest_step else None,
                "over_target": bool(times) and statistics.median(times) > stage.target_seconds,
            }
        )
    stops: dict[str, int] = {}
    for receipt in failing:
        where = stopped_at(path, steps_of(receipt))
        stops[where] = stops.get(where, 0) + 1
    medians = [s["median_seconds"] for s in stages]
    return {
        "path": path.title,
        "gate": path.gate,
        "runs": len(receipts),
        "passed": len(passing),
        "newest_pass": str(passing[0].get("recorded_at") or "") if passing else "",
        "target_seconds": sum(s.target_seconds for s in path.stages),
        "median_total_seconds": round(sum(medians), 1) if medians and all(m is not None for m in medians) else None,
        "stages": stages,
        "failed_runs_stopped_at": stops,
    }


def _fmt(seconds: float | None) -> str:
    if seconds is None:
        return "-"
    return f"{seconds:.0f} s" if seconds < 120 else f"{seconds / 60:.1f} min"


def render(summaries: list[dict[str, Any]]) -> str:
    lines = []
    for s in summaries:
        lines.append(f"{s['path']}  ({s['passed']} of the last {s['runs']} runs passed; newest pass {s['newest_pass'][:10] or 'none'})")
        lines.append(f"  {'stage':<22} {'target':>8} {'newest':>8} {'median':>8} {'slowest':>8}  slowest step in the newest run")
        for st in s["stages"]:
            flag = "  OVER" if st["over_target"] else ""
            step = f"{st['slowest_step']['step']} {_fmt(st['slowest_step']['seconds'])}" if st["slowest_step"] else "-"
            lines.append(
                f"  {st['stage']:<22} {_fmt(st['target_seconds']):>8} {_fmt(st['newest_seconds']):>8} "
                f"{_fmt(st['median_seconds']):>8} {_fmt(st['slowest_seconds']):>8}  {step}{flag}"
            )
        lines.append(f"  {'total':<22} {_fmt(s['target_seconds']):>8} {'':>8} {_fmt(s['median_total_seconds']):>8}")
        if s["failed_runs_stopped_at"]:
            stops = ", ".join(f"{where} x{count}" for where, count in sorted(s["failed_runs_stopped_at"].items(), key=lambda kv: -kv[1]))
            lines.append(f"  failed runs stopped at: {stops}")
        lines.append("")
    lines.append("Not measured by a robot yet:")
    for name, why in UNMEASURED:
        lines.append(f"  {name}: {why}")
    lines.append("Robot times are a floor: a person reads, hesitates and switches windows.")
    return "\n".join(lines)
