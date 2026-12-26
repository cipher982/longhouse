"""Stop, pressed in a Longhouse client, ends the turn that is running, in every Helm and Console cell.

``stop``: the harness opens a session as ``steer`` does, sends one message from the app, and the scripted model answers it
with a shell command that sleeps for a minute. Once that command runs as a process on this machine and the host offers
Stop, the harness posts to the route the web app's Stop button posts to: ``interrupt-live`` for Helm,
``turns/current/interrupt`` for Console (iOS uses that one too). Then all of this must hold:

- the sleeping command's process is gone long before it could have finished (``KEEPS_COMMAND_RUNNING``: Codex Helm keeps it);
- the served session says the person stopped the turn: its turn end reads interrupted, never completed, the headline is at
  rest and a Console result reads cancelled (``RECORDS_NO_END``: agy leaves no end to serve);
- the model gets no further request of that turn. The scripted model holds an answer (``continued``) for any request that
  carries the command and is not the follow-up, so a provider that goes on is counted and not left to loop;
- the session is still usable: the next message is delivered, reaches the model once and is served with one reply.

The command names its own duration to six decimals, so a process and a model request are matched to this cell and no other,
and an unrelated ``sleep`` on the machine is never mistaken for it.
"""

from __future__ import annotations

import contextlib
import json
import os
import secrets
import signal
import subprocess
import time
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from typing import Any

from zerg.qa.pty_session import ProviderPtySession
from zerg.qa.terminal_truth_command import CONTRACTS
from zerg.qa.terminal_truth_command import REPLY_WAIT_S
from zerg.qa.terminal_truth_command import RUNNING_STATES
from zerg.qa.terminal_truth_command import served_primary
from zerg.qa.terminal_truth_command import served_view
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_provider_error import provider_records
from zerg.qa.terminal_truth_provider_error import timeline_rows
from zerg.qa.terminal_truth_providers import ProviderDriver
from zerg.qa.terminal_truth_providers import _version
from zerg.qa.terminal_truth_pty import _wait_ready
from zerg.qa.terminal_truth_scenarios import end_codex_sessions
from zerg.qa.terminal_truth_steer import SERVED_WAIT_S
from zerg.qa.terminal_truth_steer import SETTLE_S
from zerg.qa.terminal_truth_steer import _wait
from zerg.qa.terminal_truth_steer import finish_cell
from zerg.qa.terminal_truth_steer import host_view
from zerg.qa.terminal_truth_steer import judge_served
from zerg.qa.terminal_truth_steer import run_input_suite
from zerg.qa.terminal_truth_steer import send
from zerg.qa.terminal_truth_steer import send_first
from zerg.qa.terminal_truth_steer import served_rows
from zerg.qa.terminal_truth_steer import start_terminal
from zerg.qa.terminal_truth_verdicts import CellSpec

SCENARIOS = ("stop",)
TOOL_SLEEP_S = 60  # longer than every wait below that a dropped stop would have to outlast
TOOL_START_WAIT_S = 20.0  # the model's tool call to its process
OFFER_WAIT_S = 8.0  # the process running to the host offering Stop; the host trails the engine by about 0.5 s
TOOL_GONE_WAIT_S = 10.0  # the accepted stop to the command's process being gone
SERVED_STOPPED_WAIT_S = 20.0  # the accepted stop to the served session showing it
# Cells whose provider can only be stopped between model steps: the running command finishes first (schemas/managed_providers.yml,
# antigravity interrupt). Their command is short and may end by itself; what the stop must do is prevent the next step.
STOPS_BETWEEN_STEPS = {("antigravity", "helm")}
BETWEEN_STEPS_SLEEP_S = 6  # inside the 10 s agy keeps a command in the foreground
# What a provider itself does with a stop, where that is less than the rest do. Each is held to exactly this: a cell that
# starts doing better fails too, so its entry here and its row in schemas/managed_providers.yml cannot go stale.
# Codex ends the turn and keeps its background terminals, as Esc does; its own ``/stop`` ends those (0.180.0).
KEEPS_COMMAND_RUNNING = {("codex", "helm")}
STILL_RUNNING_AFTER_S = 3.0  # every other provider's command was gone within a second
# agy writes nothing in its transcript for a turn stopped after a tool call, so no turn end can be served (1.6.4).
RECORDS_NO_END = {("antigravity", "helm"), ("antigravity", "console")}
# Requests a provider makes beside the conversation, by words only their prompt has: Claude's guess at the person's next
# prompt (2.1.358), and OMP's session title, title card and next-prompt guess (19.8.14). They carry the conversation, so
# without these each one would be counted as the stopped turn going on or as the next message sent twice.
SIDE_REQUESTS = {
    "claude": (("Reply with ONLY the suggestion", "latest"),),
    "omp": (
        ("</title-request>", "latest"),
        ("</composer-prediction>", "latest"),
        ("You are a title function for a coding agent", "any_text"),
        ("You head coding-agent session titles", "any_text"),
    ),
}
# The outcomes the web and iOS transcript word as "Interrupted after ..." (presentTranscript.ts).
STOPPED_OUTCOMES = {"interrupted", "aborted"}
# Headlines of a session at rest. A Console session has no process between turns, so its run may read ended; for Helm that
# would mean the stop took the terminal down with the turn.
RESTING_KEYS = {"helm": {"idle"}, "console": {"idle", "ready", "ended"}}
# Cursor's CLI reaches only Cursor's servers, so its cells run a fake cursor-agent: how the fake stops proves nothing about
# the provider.
NO_REAL_BINARY = {"cursor": "Cursor's cells run a fake cursor-agent, and this scenario is about how the real binary stops"}


@dataclass
class StopPlan:
    spec: CellSpec
    nonce: str
    tool: str = ""  # the command's own duration, the text that names its process and its requests
    turns: list[dict[str, Any]] = field(default_factory=list)
    not_measured: str = ""

    @property
    def first(self) -> str:
        return f"TTRUTH{self.nonce} run the sleeping command, then report"

    @property
    def after(self) -> str:
        return f"TTAFTER{self.nonce} are you still there"

    @property
    def between_steps(self) -> bool:
        return (self.spec.provider, self.spec.mode) in STOPS_BETWEEN_STEPS

    @property
    def keeps_command(self) -> bool:
        return (self.spec.provider, self.spec.mode) in KEEPS_COMMAND_RUNNING

    @property
    def records_no_end(self) -> bool:
        return (self.spec.provider, self.spec.mode) in RECORDS_NO_END

    def turn_id(self, name: str) -> str:
        return f"{self.spec.key}:{name}"


def stop_supported(spec: CellSpec) -> bool:
    """Whether the provider's contract gives this mode a stop: ``<provider>.interrupt`` (Helm) or ``.turn_interrupt`` (Console)."""

    verb = {"helm": "interrupt", "console": "turn_interrupt"}[spec.mode]
    for item in json.loads(CONTRACTS.read_text(encoding="utf-8"))["providers"]:
        if item["provider"] == spec.provider:
            return f"{spec.provider}.{verb}" in (item.get("machine_control_supports") or [])
    return False


def plan_stop_cell(spec: CellSpec) -> StopPlan:
    nonce = secrets.token_hex(3)
    if spec.mode not in ("helm", "console"):
        return StopPlan(spec, nonce, not_measured="not measured: Longhouse has no control path to a Shadow session")
    if spec.provider in NO_REAL_BINARY:
        return StopPlan(spec, nonce, not_measured=f"not measured: {NO_REAL_BINARY[spec.provider]}")
    if not stop_supported(spec):
        return StopPlan(spec, nonce, not_measured=f"not measured: schemas/managed_providers.yml gives {spec.key} no stop")
    plan = StopPlan(spec, nonce)
    plan.tool = f"{BETWEEN_STEPS_SLEEP_S if plan.between_steps else TOOL_SLEEP_S}.{secrets.randbelow(10**6):06d}"
    # agy appends its own context after the person's message (antigravity_scripted_lane.py).
    scope = "any_user" if spec.provider == "antigravity" else "latest"
    # First match wins, and the follow-up's request still carries the stopped turn, so it is listed first. So do the
    # requests a provider makes on its own beside the turn, which continue nothing.
    plan.turns = [
        *(
            {"id": plan.turn_id(f"side{n}"), "match": text, "match_scope": where, "reply": "<title/>"}
            for n, (text, where) in enumerate(SIDE_REQUESTS.get(spec.provider, ()))
        ),
        {"id": plan.turn_id("after"), "match": f"TTAFTER{nonce}", "match_scope": scope, "reply": f"TTAFTEROK{nonce} yes"},
        {"id": plan.turn_id("continued"), "match": plan.tool, "match_scope": "any_text", "reply": f"TTCONTINUED{nonce} done"},
        {
            "id": plan.turn_id("first"),
            "match": f"TTRUTH{nonce}",
            "match_scope": scope,
            # The full path: OMP's shell runs a bare ``sleep`` inside OMP itself, which leaves no process to look for.
            "tool_call": {"type": "shell", "command": f"/bin/sleep {plan.tool}; echo TTSLEPT{nonce}"},
        },
    ]
    return plan


def tool_processes(plan: StopPlan) -> list[tuple[int, str]]:
    """(pid, command line) of the cell's sleeping command, its shell and any sandbox around them. A zombie has stopped."""

    # ``ww``: the whole command line, or ps cuts it at 80 columns when it writes to a pipe.
    listing = subprocess.run(["ps", "-axww", "-o", "pid=,stat=,command="], capture_output=True, text=True, check=False).stdout
    found = []
    for line in listing.splitlines():
        pid, stat, command = [*line.split(None, 2), "", "", ""][:3]
        if plan.tool in command and pid.isdigit() and int(pid) != os.getpid() and not stat.startswith("Z"):
            found.append((int(pid), command[:200]))
    return found


def press_stop(api: RuntimeApi, sid: str, mode: str) -> dict[str, Any]:
    route = "turns/current/interrupt" if mode == "console" else "interrupt-live"
    status, body = api.post_raw(f"/api/sessions/{sid}/{route}", {}, browser=True)
    dispatched = False
    with contextlib.suppress(ValueError, AttributeError):
        dispatched = json.loads(body).get("interrupt_dispatched") is True
    return {"route": route, "http_status": status, "dispatched": dispatched, "response": body[:400]}


def served_facts(plan: StopPlan, view: dict[str, Any]) -> dict[str, Any]:
    """What the workspace a web or iOS client reads says about the stopped turn and the session."""

    session = view.get("session") or {}
    state = session.get("session_state") or {}
    rows = timeline_rows(view)

    def row_of(marker: str) -> int | None:
        said = (i for i, r in enumerate(rows) if r.get("role") == "user" and f"{marker}{plan.nonce}" in str(r.get("content_text") or ""))
        return next(said, None)

    start, end = row_of("TTRUTH"), row_of("TTAFTER")
    turn = rows[start:end] if start is not None else []
    return {
        "headline": served_primary(view).get("key"),
        "activity": (state.get("activity") or {}).get("state"),
        "stop": ((state.get("control") or {}).get("actions") or {}).get("interrupt") or {},
        "last_turn": (session.get("last_turn") or {}).get("outcome"),
        "last_result": state.get("last_result_outcome"),
        "turn_ends": [str((r.get("turn_end") or {}).get("outcome")) for r in turn if r.get("turn_end")],
        "turn_rows": len(turn),
    }


def _wrong_end(plan: StopPlan, ends: Sequence[str]) -> str:
    """Why these are not the ends the stopped turn should have; empty when they are."""

    if plan.records_no_end:
        return f"the stopped turn's end reads {list(ends)}, where RECORDS_NO_END says it has none" if ends else ""
    if not ends or not set(ends) <= STOPPED_OUTCOMES:
        return f"the stopped turn's end reads {ends or 'nothing'}, not interrupted"
    return ""


def _command_check(plan: StopPlan, survivors: list[Any] | None, gone_s: object) -> tuple[str, str, bool, str]:
    if plan.keeps_command:
        name, ok = "the command keeps running, as this provider's own stop leaves it", bool(survivors)
    else:
        name = "the command's process is gone" + (
            " (this provider lets it finish)" if plan.between_steps else ", long before its sleep ends"
        )
        ok = survivors == []
    seen = "never looked" if survivors is None else f"still running: {survivors}"[:400] if survivors else f"gone after {gone_s} s"
    return ("tool_gone", name, ok, seen)


def not_shown_stopped(plan: StopPlan, facts: dict[str, Any]) -> str:
    """Why the served session does not say the person stopped the turn; empty when it does."""

    ends = facts.get("turn_ends") or []
    if facts.get("activity") in RUNNING_STATES:
        return "it still shows the turn running"
    if facts.get("headline") not in RESTING_KEYS[plan.spec.mode]:
        return f"its headline is {facts.get('headline')!r}, not at rest"
    if fault := _wrong_end(plan, ends):
        return fault
    if not plan.records_no_end and facts.get("last_turn") not in STOPPED_OUTCOMES:
        return f"its last turn reads {facts.get('last_turn')!r}, not interrupted"
    if plan.spec.mode == "console" and facts.get("last_result") != "cancelled":
        return f"its result reads {facts.get('last_result')!r}, not cancelled"
    return ""


def judge_stop(plan: StopPlan, obs: dict[str, Any]) -> list[tuple[str, str, bool, str]]:
    """(stage, check, ok, detail) in the order a working stop passes them. An observation that was never made fails its check."""

    offered, stop, stopped = obs.get("offered") or {}, obs.get("stop") or {}, obs.get("stopped") or {}
    follow, kept = obs.get("follow") or {}, obs.get("kept") or {}
    fault = not_shown_stopped(plan, stopped) if stopped else "never read"
    kept_ends = kept.get("turn_ends") or []
    first_before, first_after = obs.get("first_before") or 0, obs.get("first_after") or 0
    continued = obs.get("continued")
    follow_requests = obs.get("follow_requests") or 0
    answered, rows_detail = obs.get("follow_rows") or (False, "never read")
    return [
        ("first_turn", "the model answers the first message with the sleeping command", first_before == 1, f"answers={first_before}"),
        ("tool_running", "the command runs as a process", bool(obs.get("tool")), str(obs.get("tool") or "no process")[:300]),
        (
            "stop_offered",
            "the host shows the turn running and offers Stop",
            (offered.get("stop") or {}).get("state") == "available" and offered.get("activity") in RUNNING_STATES,
            json.dumps(offered)[:300],
        ),
        (
            "stop_accepted",
            "the app's stop route accepts the stop",
            stop.get("http_status") == 200 and stop.get("dispatched") is True,
            json.dumps(stop)[:400],
        ),
        _command_check(plan, obs.get("survivors"), obs.get("gone_s")),
        (
            "served_stopped",
            "the served session says the person stopped the turn",
            not fault,
            f"{fault} {json.dumps(stopped)}".strip()[:500],
        ),
        (
            "not_continued",
            "the model gets no further request of the stopped turn",
            continued == 0 and first_after == first_before,
            f"continuing requests={continued}, first message sent again={first_after - first_before}",
        ),
        (
            "follow_up",
            "the next message is delivered and reaches the model once",
            follow.get("status") == "delivered" and follow_requests == 1,
            f"status={follow.get('status')} requests={follow_requests} error={str(follow.get('last_error') or '')[:240]}",
        ),
        ("follow_up_served", "the served transcript shows it once, then one reply to it", bool(answered), str(rows_detail)),
        (
            "still_stopped",
            "after it, the stopped turn still reads as it did",
            bool(kept) and not _wrong_end(plan, kept_ends),
            f"turn ends={kept_ends}",
        ),
    ]


def run_stop_cell_in(pas: Any, plan: StopPlan, *, ready_timeout: float, drivers: dict[str, ProviderDriver]) -> dict[str, Any]:
    spec = plan.spec
    provider, mode = spec.provider, spec.mode
    out: dict[str, Any] = {
        "cell": spec.key,
        "provider": provider,
        "mode": mode,
        "scenario": spec.scenario,
        "nonce": plan.nonce,
        "provider_version": _version(pas.binaries[provider]),
        "engine_version": _version(str(pas.engine)),
    }
    workspace = pas.root / "w" / provider / f"{mode}-{plan.nonce}"
    workspace.mkdir(parents=True)
    recording, timing = pas.root / f"terminal-{provider}-{spec.scenario}.raw", pas.root / f"terminal-{provider}-{spec.scenario}.timing"
    api = RuntimeApi(pas.host.url, pas.host.token, workspace=workspace, device_id=pas.host.device_id)
    session: ProviderPtySession | None = None
    obs: dict[str, Any] = {}
    sends: list[dict[str, Any]] = []
    started, started_wall = time.monotonic(), time.time()

    def requests(name: str) -> int:
        return pas.model.received_requests([plan.turn_id(name)])

    def look(key: str) -> dict[str, Any]:
        obs[key] = served_facts(plan, served_view(api, sid))
        return obs[key]

    try:
        if mode == "helm":
            session = start_terminal(pas, provider, workspace, recording, timing)
            _wait_ready(session, recording, timing, drivers[provider].ready_text, ready_timeout, drivers[provider].answers)
        sid, first = send_first(pas, spec, api, workspace, session, plan.first)
        out["session_id"] = sid
        sends.append(first)
        if not _wait(lambda: requests("first") >= 1, REPLY_WAIT_S):
            raise RuntimeError(f"the model never received the first message ({json.dumps(first)[:300]})")

        def tool_started() -> bool:
            obs["tool"] = tool_processes(plan)
            return bool(obs["tool"])

        # Both must be true before the stop, or there is nothing to stop and nothing is proven.
        running = _wait(tool_started, TOOL_START_WAIT_S)
        obs["first_before"] = requests("first")
        if not running:
            raise RuntimeError("the sleeping command never started")

        def offered() -> bool:
            facts = look("offered")
            return facts["stop"].get("state") == "available" and facts["activity"] in RUNNING_STATES

        if not _wait(offered, OFFER_WAIT_S):
            raise RuntimeError("the host never offered Stop while the command ran")
        obs["stop"] = press_stop(api, sid, mode)
        pressed = time.monotonic()

        def tool_gone() -> bool:
            obs["survivors"] = tool_processes(plan)
            return not obs["survivors"]

        own_end = BETWEEN_STEPS_SLEEP_S if plan.between_steps else 0
        _wait(tool_gone, STILL_RUNNING_AFTER_S if plan.keeps_command else TOOL_GONE_WAIT_S + own_end)
        obs["gone_s"] = round(time.monotonic() - pressed, 1)
        _wait(lambda: not not_shown_stopped(plan, look("stopped")), SERVED_STOPPED_WAIT_S)
        out["stopped_shown_s"] = round(time.monotonic() - pressed, 1)

        obs["follow"] = send(api, sid, plan.after, intent="auto")
        sends.append(obs["follow"])
        _wait(lambda: requests("after") >= 1, REPLY_WAIT_S)

        def answered() -> bool:
            obs["follow_rows"] = judge_served(plan.nonce, served_rows(api, sid), sent="TTAFTER", answer="TTAFTEROK")
            return obs["follow_rows"][0]

        _wait(answered, SERVED_WAIT_S)
        # A stopped turn that comes back, and a message answered twice, both show up only after the first answer.
        time.sleep(SETTLE_S)
        answered()
        look("kept")
        obs.update(first_after=requests("first"), continued=requests("continued"), follow_requests=requests("after"))
    except Exception as exc:  # noqa: BLE001 - becomes the cell's failure reason
        out["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        # Closing the terminal detaches a Codex bridge, so its session is ended first, as the steer cells do.
        if provider == "codex" and mode == "helm":
            out.update(end_codex_sessions(pas, sorted(api.known_sessions)))
        if session is not None:
            session.close()
        # A stop that failed leaves the command asleep, and its command line does not name the pass directory that
        # the pass's own sweep looks for.
        for pid, _command in tool_processes(plan):
            with contextlib.suppress(ProcessLookupError, PermissionError):
                os.kill(pid, signal.SIGKILL)
    out["sends"], out["observed"] = sends, obs
    finish_cell(out, judge_stop(plan, obs), recording, started)
    if out["outcome"] == "fail":
        if "session_id" in out:
            out["host_view"] = host_view(api, out["session_id"])
        out["provider_records"] = provider_records(pas.home, started_wall)
    return out


def run_stop_suite(specs: Sequence[CellSpec], **options: Any) -> list[dict[str, Any]]:
    """Run each stop cell in a pass of its own (``run_input_suite`` names the options)."""

    return run_input_suite(specs, planner=plan_stop_cell, runner=run_stop_cell_in, unmeasured="not_measured", **options)
