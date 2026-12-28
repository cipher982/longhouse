"""A steer sent from a Longhouse client enters the turn that is running, in every Helm and Console cell.

``steer`` (Helm and Console cells): the harness opens a session (Helm: ``longhouse <provider>`` in a PTY; Console:
``POST /api/agents/sessions``), sends one message from the app, and the scripted model answers it with a shell tool
call that sleeps. While the tool runs, the harness sends a second message with ``intent: "steer"``, exactly as the
web composer does when a turn is running. The scripted model holds three answers:

- ``settled``: any request after the steered reply (a neutral answer, so one steer gets one reply);
- ``steered``: any request that carries the steer marker, wherever the provider put it (Claude passes a mid-turn
  steer as hook context in a system message);
- ``closed``: a request that carries the tool's output but not the steer, which is what a provider sends when the steer
  did not enter the running turn (it was queued for the next one, or dropped);
- ``first``: the opening message, answered with the sleeping tool call.

So the turn is steered exactly when the request after the tool result carries the steer: ``steered`` is served and
``closed`` never is. The tool prints its marker through ``printf`` arguments, so the literal marker is only in the
tool's output, never in the call. Then the served transcript must show the steer once, as a user message, followed by
exactly one reply to it; and a last ordinary message must still reach the model (the steer did not leave the session
wedged).

Nothing here needs a real model: the provider binary, the Machine Agent, the Runtime Host and the delivery path are
all real, and only the model endpoint is scripted. Whether a real model obeys a steer is the model's business, not the
harness's. Cursor's binary talks only to Cursor's servers, so its Helm cell runs the fake cursor-agent
(fake_cursor/cursor-agent), whose TUI steers as Cursor's does: the launcher types the text and Enter (queued), then Enter
on the empty prompt, and the queue joins the running generation at its next tool boundary. Cursor Console runs
``cursor-agent --print``, which reads no input once started, so that cell is not measured.

Two Console scenarios aim at the edges of a turn, where a person on a phone lands without meaning to:

- ``steer_early``: the steer is sent the moment the host serves the first turn as running, while the scripted model is
  still holding its first answer (a gate), so it reaches the Machine Agent before the provider has produced anything and
  possibly before the adapter has the turn's control channel. It must enter that turn exactly as ``steer`` does, or,
  when the provider has not called the model yet, ride that first call with the first message (Pi drains its steering
  queue before its first model call): either way the model sees both before it answers, and answers once.
- ``follow_up``: the first turn is a plain reply; the next message is sent (``intent: "auto"``, as the composer sends)
  the moment the model has answered, so it lands as the turn ends. It must reach the provider as the next turn of the
  same live session, be answered once, and leave the session free for one more message. On Codex Helm we explicitly queue
  a follow-up with a PNG and check for native image content in the model request.
"""

from __future__ import annotations

import base64
import contextlib
import json
import os
import re
import secrets
import shutil
import sqlite3
import tempfile
import time
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

import httpx

from zerg.qa.pty_session import ProviderPtySession
from zerg.qa.terminal_truth_command import CASE_WAIT_S
from zerg.qa.terminal_truth_command import CONTROL_WAIT_S
from zerg.qa.terminal_truth_command import REPLY_WAIT_S
from zerg.qa.terminal_truth_command import _bound_cursor_session
from zerg.qa.terminal_truth_command import _helm_argv
from zerg.qa.terminal_truth_command import _launched_session
from zerg.qa.terminal_truth_command import _send_action
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_providers import FAKE_PROVIDERS
from zerg.qa.terminal_truth_providers import PROVIDERS
from zerg.qa.terminal_truth_providers import ProviderDriver
from zerg.qa.terminal_truth_providers import _version
from zerg.qa.terminal_truth_pty import COLUMNS
from zerg.qa.terminal_truth_pty import ROWS
from zerg.qa.terminal_truth_pty import _tail_text
from zerg.qa.terminal_truth_pty import _wait_ready
from zerg.qa.terminal_truth_scenarios import _create_console_session
from zerg.qa.terminal_truth_scenarios import build_pass
from zerg.qa.terminal_truth_scenarios import end_codex_sessions
from zerg.qa.terminal_truth_scenarios import stop_pass
from zerg.qa.terminal_truth_verdicts import CellSpec

GOAL_SCENARIOS = ("goal_steer", "goal_restart")
SCENARIOS = ("steer", "steer_early", "follow_up", *GOAL_SCENARIOS)
#: Scenarios that probe a Console turn's edges (module docstring); a Helm turn is typed in its own terminal.
CONSOLE_EDGE_SCENARIOS = ("steer_early",)
EARLY_GATE_TIMEOUT_S = 25.0  # how long the model holds the first answer of steer_early before answering anyway
TOOL_SLEEP_S = 10  # how long the first turn's tool runs: the window the steer must land in
STEER_ACCEPT_S = 8.0  # the host refuses a steer (409) until it serves the turn as running; it trails the engine by ~0.5 s
STEERED_WAIT_S = TOOL_SLEEP_S + 45.0  # the steer sent to the steered reply in the model receipt
SETTLE_S = 3.0  # after the steered reply, how long a late `closed` request still counts against the cell
SERVED_WAIT_S = 30.0  # the steered reply to the served transcript showing it
# What a provider's terminal prints when a steer lands, for providers whose steer path is otherwise invisible there.
# Claude's lifecycle hook passes the steer to the model as hidden hook context and to the person as a `systemMessage`;
# the model must never see that second copy.
STEER_NOTICE = {"claude": "Longhouse steer:"}
# Console cells a steer cannot reach, by provider: the reason is the provider's, not Longhouse's.
NO_CONSOLE_STEER = {
    "cursor": "cursor-agent --print takes its one prompt on the command line and reads no input after it starts",
}


@dataclass
class SteerPlan:
    spec: CellSpec
    nonce: str
    turns: list[dict[str, Any]]
    not_measured: str = ""

    @property
    def first(self) -> str:
        if self.spec.scenario in GOAL_SCENARIOS:
            return f"/goal TTRUTH{self.nonce} continue until the tool finishes"
        return f"TTRUTH{self.nonce} run the sleeping command, then report"

    @property
    def steer(self) -> str:
        return f"TTSTEER{self.nonce} also say steered"

    @property
    def end(self) -> str:
        return f"TTEND{self.nonce} last message"

    @property
    def tool_marker(self) -> str:
        return f"TTSLEPT{self.nonce}"

    @property
    def follow(self) -> str:
        return f"TTFOLLOW{self.nonce} answer this one too"

    @property
    def gate(self) -> str:
        return f"early{self.nonce}"

    def turn_id(self, name: str) -> str:
        return f"{self.spec.key}:{name}"


def plan_steer_cell(spec: CellSpec) -> SteerPlan:
    nonce = secrets.token_hex(3)
    if spec.scenario in GOAL_SCENARIOS and (spec.mode != "console" or spec.provider != "codex"):
        return SteerPlan(spec, nonce, [], not_measured="native goal continuation runs on Codex Console")
    if spec.scenario in CONSOLE_EDGE_SCENARIOS and spec.mode != "console":
        return SteerPlan(spec, nonce, [], not_measured=f"{spec.scenario} runs Console cells (a Helm turn is typed in its own terminal)")
    if spec.scenario == "follow_up" and spec.mode == "helm" and spec.provider != "codex":
        return SteerPlan(spec, nonce, [], not_measured="the queued Helm image check uses Codex native image input")
    if spec.mode == "console" and spec.provider in NO_CONSOLE_STEER and spec.scenario != "follow_up":
        return SteerPlan(spec, nonce, [], not_measured=NO_CONSOLE_STEER[spec.provider])
    if spec.mode not in ("helm", "console"):
        return SteerPlan(spec, nonce, [], not_measured="the steer scenario runs Helm and Console cells (Shadow has no control path)")
    plan = SteerPlan(spec, nonce, [])
    # agy appends its own context after the person's message and after a tool result (antigravity_scripted_lane.py).
    scope = "any_user" if spec.provider == "antigravity" else "latest"
    if spec.scenario == "follow_up":
        plan.turns = [
            {"id": plan.turn_id("end"), "match": f"TTEND{nonce}", "match_scope": scope, "reply": f"TTENDOK{nonce} bye"},
            {"id": plan.turn_id("follow"), "match": f"TTFOLLOW{nonce}", "match_scope": scope, "reply": f"TTFOLLOWOK{nonce} answered"},
            {"id": plan.turn_id("first"), "match": f"TTRUTH{nonce}", "match_scope": scope, "reply": f"TTFIRSTOK{nonce} done"},
        ]
        return plan
    # The literal marker is only in the output: printf joins its arguments, the call carries them apart.
    command = f"sleep {TOOL_SLEEP_S}; printf '%s%s\\n' TTSLEP T{nonce}"
    # First match wins and a later request carries every earlier marker, so the newest answer is listed first.
    plan.turns = [
        {"id": plan.turn_id("end"), "match": f"TTEND{nonce}", "match_scope": scope, "reply": f"TTENDOK{nonce} bye"},
        # Once the steer is answered, a later request in the turn (agy reports a background command that finished) gets a
        # neutral reply, never the steered one again: the person sees one answer to one steer.
        {"id": plan.turn_id("settled"), "match": f"TTSTEEROK{nonce}", "match_scope": "any_text", "reply": f"TTSETTLED{nonce} noted"},
        # Anywhere in the request: Claude hands a mid-turn steer to the model as hook context in a system message.
        {"id": plan.turn_id("steered"), "match": f"TTSTEER{nonce}", "match_scope": "any_text", "reply": f"TTSTEEROK{nonce} steered"},
        {"id": plan.turn_id("closed"), "match": plan.tool_marker, "match_scope": "any_input", "reply": f"TTCLOSED{nonce} done"},
        {"id": plan.turn_id("first"), "match": f"TTRUTH{nonce}", "match_scope": scope, "tool_call": {"type": "shell", "command": command}},
    ]
    if spec.scenario in GOAL_SCENARIOS:
        # A returns an ordinary final answer without finishing the goal. Only Codex can start B.
        # B starts the sleeping tool, accepts a steer, and marks the goal complete.
        plan.turns[-1].update(match=f"TTCONTINUE{nonce}", match_scope="any_text")
        # End the goal even on a missed steer. Otherwise the scripted model
        # would keep returning the same answer on every autonomous retry.
        finish = {"name": "update_goal", "arguments": {"status": "complete"}}
        plan.turns[2]["tool_call"] = finish
        plan.turns[3]["tool_call"] = finish
        plan.turns.insert(1, {"id": plan.turn_id("missed"), "match": f"TTCLOSED{nonce}", "match_scope": "any_text", "reply": "done"})
        plan.turns.append(
            {"id": plan.turn_id("goal"), "match": f"TTRUTH{nonce}", "match_scope": "any_text", "reply": f"TTCONTINUE{nonce} progress"}
        )
        if spec.scenario == "goal_restart":
            plan.turns[-1].update(wait_gate=plan.gate, gate_timeout_s=EARLY_GATE_TIMEOUT_S)
    if spec.scenario == "steer_early":
        # The first answer waits until the steer has been delivered (or the gate times out): the steer lands before the
        # provider has produced a token.
        plan.turns[-1] = {**plan.turns[-1], "wait_gate": plan.gate, "gate_timeout_s": EARLY_GATE_TIMEOUT_S}
    return plan


def send(api: RuntimeApi, sid: str, text: str, *, intent: str, png: bytes | None = None) -> dict[str, Any]:
    """Send ``text`` through the app's input route and follow its receipt to delivered or failed."""

    request_id = f"tt-{secrets.token_hex(5)}"
    fields = {"text": text, "intent": intent, "client_request_id": request_id}
    if png is None:
        status, body = api.post_raw(f"/api/sessions/{sid}/input", fields, browser=True)
    else:
        response = httpx.post(
            f"http://{api.host}:{api.port}/api/sessions/{sid}/inputs-multipart",
            headers=api._headers(browser=True),
            data=fields,
            files={"attachments": ("pixel.png", png, "image/png")},
            timeout=30,
        )
        status, body = response.status_code, response.text
    out: dict[str, Any] = {"text": text, "intent": intent, "http_status": status, "response": body[:600]}
    if status >= 300:
        out["status"] = "rejected"
        return out
    if png is not None:
        out["outcome"] = json.loads(body).get("outcome")
    deadline = time.monotonic() + CASE_WAIT_S
    receipt: dict[str, Any] = {}
    while time.monotonic() < deadline:
        got, rows = api.get(f"/api/sessions/{sid}/inputs?client_request_id={request_id}", browser=True)
        if got == 200:
            with contextlib.suppress(ValueError):
                found = json.loads(rows)
                receipt = found[0] if found else {}
        state = str(receipt.get("delivery_status") or receipt.get("status") or "")
        if state in ("delivered", "failed", "cancelled"):
            break
        time.sleep(0.5)
    out["status"] = str(receipt.get("delivery_status") or receipt.get("status") or "unknown")
    out["last_error"] = receipt.get("last_error")
    return out


def send_steer(api: RuntimeApi, sid: str, text: str) -> dict[str, Any]:
    """A steer, retried while the host does not yet serve the turn as running (409 ``steer_requires_active_turn``).

    The tool sleeps for ``TOOL_SLEEP_S``, so a host that never accepts the steer inside ``STEER_ACCEPT_S`` is a failure,
    not a slow start. Each try is a new request id: a refused steer was never accepted, so it is not a retry of one.
    """

    deadline = time.monotonic() + STEER_ACCEPT_S
    tries = 0
    while True:
        tries += 1
        sent = send(api, sid, text, intent="steer")
        if sent["http_status"] != 409 or "steer_requires_active_turn" not in sent["response"] or time.monotonic() > deadline:
            sent["tries"] = tries
            return sent
        time.sleep(0.3)


#: What the browser detail route says about the session's turn: the runtime columns and the state facts that decide
#: whether a parked send may drain. The machine route (``/api/agents/sessions/{id}``) drops all of these.
HOST_VIEW_SESSION_KEYS = (
    "status",
    "runtime_phase",
    "display_phase",
    "phase_started_at",
    "last_progress_at",
    "last_activity_at",
    "runtime_source",
    "terminal_state",
    "presence_state",
    "presence_tool",
    "presence_updated_at",
    "active_tool",
    "confidence",
)
HOST_VIEW_STATE_KEYS = ("run", "activity", "turn", "control", "host", "presentation")
HOST_VIEW_INPUT_KEYS = ("text", "intent", "status", "disposition", "delivery_status", "turn", "last_error", "created_at")


def host_view(api: RuntimeApi, sid: str) -> dict[str, Any]:
    """What the host believed when a send stayed queued: its served runtime state and every input receipt.

    A CI failure keeps no host log, so this is the only record of whether the host still saw the turn running (the
    send is parked until a turn boundary) or saw it end and never drained the queue.
    """

    view: dict[str, Any] = {}
    status, body = api.get(f"/api/timeline/sessions/{sid}", browser=True)
    view["session_http_status"] = status
    with contextlib.suppress(ValueError):
        detail = json.loads(body) if status == 200 else {}
        if isinstance(detail, dict):
            view["session"] = {k: detail.get(k) for k in HOST_VIEW_SESSION_KEYS}
            state = detail.get("session_state")
            if isinstance(state, dict):
                view["session_state"] = {k: state.get(k) for k in HOST_VIEW_STATE_KEYS}
    status, body = api.get(f"/api/sessions/{sid}/inputs", browser=True)
    view["inputs_http_status"] = status
    with contextlib.suppress(ValueError):
        rows = json.loads(body) if status == 200 else []
        view["inputs"] = [{k: r.get(k) for k in HOST_VIEW_INPUT_KEYS} for r in rows if isinstance(r, dict)]
    return view


def served_rows(api: RuntimeApi, sid: str) -> list[dict[str, Any]]:
    status, body = api.get(f"/api/agents/sessions/{sid}/events?limit=1000")
    if status != 200:
        return []
    with contextlib.suppress(ValueError):
        events = json.loads(body).get("events")
        return [e for e in events if isinstance(e, dict)] if isinstance(events, list) else []
    return []


def judge_served(nonce: str, rows: Sequence[dict[str, Any]], *, sent: str = "TTSTEER", answer: str = "TTSTEEROK") -> tuple[bool, str]:
    """The message shows once, as a user message, and the one reply to it is served after it."""

    sent_at = [i for i, r in enumerate(rows) if r.get("role") == "user" and f"{sent}{nonce}" in str(r.get("content_text") or "")]
    reply_at = [i for i, r in enumerate(rows) if r.get("role") == "assistant" and f"{answer}{nonce}" in str(r.get("content_text") or "")]
    ok = len(sent_at) == 1 and len(reply_at) == 1 and reply_at[0] > sent_at[0]
    return ok, f"user rows={len(sent_at)} reply rows={len(reply_at)} of {len(rows)} events"


def open_gate(pas: Any, name: str) -> bool:
    """Let the scripted model answer the request it is holding behind ``name``."""

    import urllib.request

    with contextlib.suppress(OSError):
        request = urllib.request.Request(f"{pas.model.endpoint}/_scripted_model/gates/{name}/open", data=b"", method="POST")
        with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310 - the pass's own loopback model
            return response.status == 200
    return False


def _request_bodies() -> list[str]:
    """Every model request of the cell so far, oldest first (the dump files are named by arrival time)."""

    dump = os.environ.get("TT_DUMP_REQUESTS_DIR")
    return [path.read_text() for path in sorted(Path(dump).glob("*.json"))] if dump else []


def _is_auxiliary_request(body: str) -> bool:
    """True for sidecar calls (token counting, conversation title generation) that are not agent turns."""

    with contextlib.suppress(ValueError, TypeError, AttributeError):
        parsed = json.loads(body)
        path = str(parsed.get("path") or "")
        if path.endswith((":countTokens", "/messages/count_tokens")):
            return True
        payload = parsed.get("payload")
        if isinstance(payload, dict):
            sys_inst = payload.get("systemInstruction")
            if isinstance(sys_inst, dict):
                parts = sys_inst.get("parts") or []
                if any(isinstance(p, dict) and "conversation title generator" in str(p.get("text") or "").lower() for p in parts):
                    return True
    return False


def steer_joined_first(plan: SteerPlan) -> bool:
    """A model request carries the first message and the steer together: the provider sent both in one request.

    Only asked while the model has answered no request for the first message alone (`first_answered`), so a request
    with the first message and no steer was abandoned unanswered. Codex 0.179 does that when the steer arrives while
    the scripted model still holds its first request: it drops the request and resends the first message with the
    steer (6 of 21 steer_early runs on cube-proof, 2026-12-19). Requiring the earliest request to carry both
    failed those runs although the steer rode the request that was answered. A steer delivered after the tool is not
    mistaken for this: by then the model has answered the first message's request with the tool call."""

    first = json.dumps(plan.first)[1:-1]
    steer = json.dumps(plan.steer)[1:-1]
    return any(steer in body for body in _request_bodies() if not _is_auxiliary_request(body) and first in body)


def notice_kept_from_model(plan: SteerPlan, notice: str) -> tuple[bool, str]:
    """No model request carries the terminal notice, judged over requests that prove the steer itself got through."""

    bodies = _request_bodies()
    marker = json.dumps(plan.steer)[1:-1]
    carried = sum(1 for body in bodies if marker in body)
    leaked = sum(1 for body in bodies if notice in body)
    return carried > 0 and leaked == 0, f"requests={len(bodies)} carrying_steer={carried} carrying_notice={leaked}"


def notice_on_screen(recording: Path, plan: SteerPlan, notice: str) -> bool:
    """The notice and the steer's own text on the rendered terminal (the model's reply never repeats the text)."""

    with contextlib.suppress(OSError):
        raw = recording.read_bytes().decode("utf-8", errors="replace")
        text = " ".join(re.sub(r"\x1b\[[0-9;?]*[A-Za-z]|\x1b\][^\x07]*\x07", " ", raw).split())
        return re.search(re.escape(notice) + r"\s*" + re.escape(plan.steer), text) is not None
    return False


def _wait(predicate: Callable[[], bool], seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.5)
    return predicate()


class _CellDone(Exception):
    """A scenario that judged everything it measures before the steer path below it."""


def _follow_up(
    api: RuntimeApi,
    plan: SteerPlan,
    sid: str,
    served: Callable[[Sequence[str]], int],
    checks: list[tuple[str, str, bool, str]],
    sends: list[dict[str, Any]],
    out: dict[str, Any],
) -> None:
    """The next message sent the moment the model has answered: the next turn of the same live session."""

    answered = _wait(lambda: served([plan.turn_id("first")]) >= 1, REPLY_WAIT_S)
    checks.append(("first_turn", "the first message reaches the model and is answered", answered, sends[-1].get("status", "")))
    if not answered:
        raise RuntimeError("the model never answered the first message")
    if plan.spec.mode == "helm":
        # Explicit follow-up always uses the queue, even if the first turn has already ended.
        pixel = base64.b64decode("iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=")
        follow = send(api, sid, plan.follow, intent="follow_up", png=pixel)
        queued = follow.get("outcome") == "queued"
        checks.append(("queued", "the host queues the image follow-up", queued, follow["response"][:180]))
    else:
        follow = send(api, sid, plan.follow, intent="auto")
    sends.append(follow)
    detail = f"status={follow.get('status')} http={follow['http_status']}"
    if follow.get("status") != "delivered":
        detail += f" error={(follow.get('last_error') or follow['response'] or '')[:240]}"
    checks.append(
        ("follow_accepted", "the message sent as the turn ends is delivered, not refused", follow.get("status") == "delivered", detail)
    )
    received = _wait(lambda: served([plan.turn_id("follow")]) >= 1, REPLY_WAIT_S)
    checks.append(("follow_received", "the model receives it", received, f"follow={served([plan.turn_id('follow')])}"))
    if plan.spec.mode == "helm":
        images = [
            part
            for raw in _request_bodies()
            if plan.follow in raw
            for message in json.loads(raw)["payload"]["input"]
            if message.get("role") == "user" and plan.follow in str(message.get("content"))
            for part in message["content"]
            if isinstance(part, dict) and part.get("type") == "input_image" and part.get("image_url", "").startswith("data:image/")
        ]
        checks.append(("image", "Codex sends the queued image to the model", bool(images), f"images={len(images)}"))
    rows: list[dict[str, Any]] = []

    def shown() -> bool:
        nonlocal rows
        rows = served_rows(api, sid)
        return judge_served(plan.nonce, rows, sent="TTFOLLOW", answer="TTFOLLOWOK")[0]

    ok = _wait(shown, SERVED_WAIT_S)
    checks.append(
        (
            "served",
            "the served transcript shows it once, then one reply to it",
            ok,
            judge_served(plan.nonce, rows, sent="TTFOLLOW", answer="TTFOLLOWOK")[1],
        )
    )
    end = send(api, sid, plan.end, intent="auto")
    sends.append(end)
    ended = _wait(lambda: served([plan.turn_id("end")]) >= 1, REPLY_WAIT_S)
    checks.append(("freed", "one more message still reaches the model (the session was freed)", ended, end.get("status", "")))
    if not ended:
        out["freed_diagnosis"] = host_view(api, sid)


def _goal_worker(pas: Any, plan: SteerPlan, sid: str) -> dict[str, Any]:
    # The model's receipt is written after its gate opens. Read the provider's
    # own start event so this also proves A was executing when the reader died.
    agent = Path(pas.shipper.engine_environment["LONGHOUSE_HOME"]) / "agent"
    claim: dict[str, Any] = {}

    def started() -> bool:
        nonlocal claim
        db = agent / "turn-claims" / "execution.sqlite3"
        if not db.is_file():
            return False
        with contextlib.closing(sqlite3.connect(f"{db.resolve().as_uri()}?mode=ro", uri=True)) as conn:
            rows = conn.execute("SELECT body FROM runs WHERE json_extract(CAST(body AS TEXT),'$.session_id')=?", (sid,)).fetchall()
        for (body,) in rows:
            row = json.loads(body)
            if row.get("session_id") == sid and row.get("provider_thread_id") and row.get("stdout_path"):
                claim = row
                with Path(row["stdout_path"]).open() as stream:
                    for line in stream:
                        if line.endswith("\n") and line.strip():
                            event = json.loads(line)
                            if event.get("method") == "turn/started" and event["params"]["threadId"] == row["provider_thread_id"]:
                                return True
        return False

    if not _wait(started, 15):
        raise RuntimeError("the native goal never started")
    if plan.spec.scenario == "goal_restart":
        # Kill only this cell's disposable Machine Agent. Make the entire transition happen
        # while its reader is down, then require steering through the recovered FIFO.
        if pas.model.served_requests([plan.turn_id("goal")]):
            raise RuntimeError("goal response escaped the gate before restart")

        def spares() -> list[int]:
            result = []
            for marker in (agent / "codex-console" / "workers").glob("*/idle.json"):
                with contextlib.suppress(OSError, ValueError):
                    worker = json.loads(marker.read_text())
                    if worker["owner"] == pas.shipper.process.pid:
                        result.append(worker["pid"])
            return result

        if not _wait(lambda: len(spares()) == 1, 5):
            raise RuntimeError("expected one anonymous Codex worker alongside the running goal")
        claim["old_spare"] = spares()[0]
        pas.shipper.process.kill()
        pas.shipper.process.wait(timeout=5)
        try:
            if not open_gate(pas, plan.gate) or not _wait(lambda: pas.model.served_requests([plan.turn_id("first")]) > 0, 15):
                raise RuntimeError("Codex did not start the continuation independently of the Machine Agent")
        finally:
            pas.shipper._restart_daemon()

        def reconnected() -> bool:
            # A new local socket exists before the host can send a steer.
            # Ignore the old daemon's status left behind by SIGKILL.
            with contextlib.suppress(OSError, ValueError):
                status = json.loads((agent / "engine-status.json").read_text())
                return (
                    status.get("daemon_pid") == pas.shipper.process.pid and status.get("control_channel", {}).get("status") == "connected"
                )
            return False

        if not _wait(reconnected, STEER_ACCEPT_S):
            raise RuntimeError("the new Machine Agent never connected to the Runtime Host")
    return claim


def _goal_closed(claim: dict[str, Any]) -> tuple[bool, str]:
    def gone(group: int) -> bool:
        try:
            os.killpg(group, 0)
        except ProcessLookupError:
            return True
        return False

    stopped = _wait(lambda: gone(claim["process_group_id"]), 15)
    if "old_spare" in claim and not gone(claim["old_spare"]):
        return False, "the anonymous worker of the previous Machine Agent survived restart"
    events = [json.loads(line) for line in Path(claim["stdout_path"]).read_text().splitlines() if line.strip()]
    native = [e for e in events if (e.get("params") or {}).get("threadId") == claim["provider_thread_id"]]
    starts = [e["params"]["turn"]["id"] for e in native if e.get("method") == "turn/started"]
    ends = [e["params"]["turn"] for e in native if e.get("method") == "turn/completed"]
    goals = [e["params"]["goal"]["status"] for e in native if e.get("method") == "thread/goal/updated"]
    completed = [turn["id"] for turn in ends if turn["status"] == "completed"]
    ok = stopped and len(set(starts)) == len(starts) == len(ends) == 2 and completed == starts and goals[-1:] == ["complete"]
    return ok, f"starts={len(starts)} ends={len(ends)} last={[t['status'] for t in ends[-3:]]} goals={goals[-5:]} group_gone={stopped}"


def start_terminal(pas: Any, provider: str, workspace: Path, recording: Path, timing: Path) -> ProviderPtySession:
    """``longhouse <provider>`` in a PTY of its own. The caller waits for its prompt, and closes it on every path."""

    return ProviderPtySession.start(
        argv=_helm_argv(pas, provider, workspace, pas.binaries[provider]),
        cwd=workspace,
        env=pas.provider_environments[provider],
        terminal_path=recording,
        timing_path=timing,
        rows=ROWS,
        columns=COLUMNS,
    )


def send_first(
    pas: Any, spec: CellSpec, api: RuntimeApi, workspace: Path, session: ProviderPtySession | None, text: str
) -> tuple[str, dict[str, Any]]:
    """(session id, the send) of a cell's first message, sent from the app.

    Helm: into the session its terminal opened, once the host offers send_input for it. Console: the first turn of a
    session made here.
    """

    if session is None:
        sid = str(_create_console_session(api, spec.provider, pas.shipper.machine_name, workspace)["session_id"])
        api.pinned_sessions = [sid]
        status, body = api.post_raw(
            f"/api/agents/sessions/{sid}/turns", {"message": text, "client_request_id": f"tt-{secrets.token_hex(4)}"}
        )
        return sid, {
            "text": text,
            "intent": "turn",
            "http_status": status,
            "response": body[:600],
            "status": "delivered" if status < 300 else "rejected",
        }
    found: str | None = None
    action: dict[str, Any] | None = None
    waited = time.monotonic()
    while time.monotonic() < waited + CONTROL_WAIT_S and session.alive():
        found = found or (_bound_cursor_session(pas, workspace) if spec.provider == "cursor" else _launched_session(api))
        if found is not None:
            action = _send_action(api, found)
            if (action or {}).get("state") == "available":
                break
        time.sleep(0.5)
    if found is None or (action or {}).get("state") != "available":
        raise RuntimeError(f"the Runtime Host never offered send_input within {CONTROL_WAIT_S:.0f}s (session {found})")
    return found, send(api, found, text, intent="auto")


def finish_cell(out: dict[str, Any], checks: Sequence[tuple[str, str, bool, str]], recording: Path, started: float) -> dict[str, Any]:
    """The cell's row: its checks, and a pass only when there are checks, all hold and nothing raised."""

    out["checks"] = [{"stage": stage, "check": name, "ok": ok, "detail": detail} for stage, name, ok, detail in checks]
    failed = next(((stage, name, detail) for stage, name, ok, detail in checks if not ok), None)
    out["outcome"] = "pass" if failed is None and "error" not in out and checks else "fail"
    if out["outcome"] == "fail":
        out["first_failed_stage"] = failed[0] if failed else "harness"
        out["reason"] = "; ".join(x for x in (out.get("error"), f"{failed[1]}: {failed[2]}" if failed else None) if x)
        if recording.exists():
            out["last_screen"] = _tail_text(recording)
    out["cell_wall_s"] = time.monotonic() - started
    return out


def run_steer_cell_in(pas: Any, plan: SteerPlan, *, ready_timeout: float, drivers: dict[str, ProviderDriver]) -> dict[str, Any]:
    spec = plan.spec
    provider, mode = spec.provider, spec.mode
    binary = pas.binaries[provider]
    out: dict[str, Any] = {
        "cell": spec.key,
        "provider": provider,
        "mode": mode,
        "scenario": spec.scenario,
        "nonce": plan.nonce,
        "provider_version": _version(binary),
        "engine_version": _version(str(pas.engine)),
    }
    workspace = pas.root / "w" / provider / f"{mode}-{plan.nonce}"
    workspace.mkdir(parents=True)
    recording, timing = pas.root / f"terminal-{provider}-{spec.scenario}.raw", pas.root / f"terminal-{provider}-{spec.scenario}.timing"
    api = RuntimeApi(pas.host.url, pas.host.token, workspace=workspace, device_id=pas.host.device_id)
    session: ProviderPtySession | None = None
    checks: list[tuple[str, str, bool, str]] = []  # (stage, what it checks, ok, detail)
    sends: list[dict[str, Any]] = []
    started = time.monotonic()
    served = pas.model.served_requests
    try:
        if mode == "helm":
            session = start_terminal(pas, provider, workspace, recording, timing)
            _wait_ready(session, recording, timing, drivers[provider].ready_text, ready_timeout, drivers[provider].answers)
        sid, first = send_first(pas, spec, api, workspace, session, plan.first)
        out["session_id"] = sid
        sends.append(first)
        worker = _goal_worker(pas, plan, sid) if spec.scenario in GOAL_SCENARIOS else None
        if spec.scenario == "follow_up":
            _follow_up(api, plan, sid, served, checks, sends, out)
            raise _CellDone
        if spec.scenario == "steer_early":
            # The model holds its first answer: the steer goes out the moment the host serves the turn as running.
            steer = send_steer(api, sid, plan.steer)
            sends.append(steer)
            answered_before = served([plan.turn_id("first")])
            received_before = pas.model.received_requests([plan.turn_id("first")])
            out["gate_opened"] = open_gate(pas, plan.gate)
            checks.append(
                (
                    "before_first_token",
                    "the steer was settled before the model answered the first message",
                    answered_before == 0,
                    f"first answers served before the steer settled={answered_before}, first requests held={received_before}",
                )
            )
        joined = False

        def first_answered() -> bool:
            nonlocal joined
            if served([plan.turn_id("first")]) >= 1:
                return True
            joined = spec.scenario == "steer_early" and served([plan.turn_id("steered")]) >= 1 and steer_joined_first(plan)
            return joined

        tool_called = _wait(first_answered, REPLY_WAIT_S)
        checks.append(
            (
                "first_turn",
                "the first message reaches the model, which starts the sleeping tool"
                + (" (or answers it with the steer that rode its first request)" if spec.scenario == "steer_early" else ""),
                tool_called,
                f"{first.get('status', '')}{': the steer rode the first model request' if joined else ''}",
            )
        )
        if not tool_called:
            raise RuntimeError("the model never received the first message")

        if spec.scenario != "steer_early":
            steer = send_steer(api, sid, plan.steer)
            sends.append(steer)
        detail = f"status={steer.get('status')} http={steer['http_status']} tries={steer['tries']}"
        if steer.get("status") != "delivered":
            detail += f" error={(steer.get('last_error') or steer['response'] or '')[:240]}"
        checks.append(
            (
                "steer_accepted",
                "the host accepts the steer while the turn runs and the provider takes it",
                steer.get("status") == "delivered",
                detail,
            )
        )

        steered = _wait(lambda: served([plan.turn_id("steered")]) >= 1, STEERED_WAIT_S)
        time.sleep(SETTLE_S)
        closed = served([plan.turn_id("closed")])
        answers = served([plan.turn_id("steered")])
        checks.append(("steer_received", "the model receives the steer", steered, f"steered={answers}"))
        checks.append(
            (
                "in_turn",
                "the steer entered the running turn (no request closed the turn without it)",
                steered and closed == 0,
                f"closed={closed}: a request carried the tool's output without the steer" if closed else "closed=0",
            )
        )

        rows: list[dict[str, Any]] = []

        def shown() -> bool:
            nonlocal rows
            rows = served_rows(api, sid)
            return judge_served(plan.nonce, rows)[0]

        ok = _wait(shown, SERVED_WAIT_S)
        checks.append(("served", "the served transcript shows the steer once, then one reply to it", ok, judge_served(plan.nonce, rows)[1]))
        notice = STEER_NOTICE.get(provider)
        if notice is not None:
            checks.append(("display_only", "the terminal copy of the steer never reaches the model", *notice_kept_from_model(plan, notice)))
            if mode == "helm":
                on_screen = _wait(lambda: notice_on_screen(recording, plan, notice), 5.0)
                checks.append(
                    (
                        "terminal",
                        "the person at the terminal sees the steer they sent",
                        on_screen,
                        "" if on_screen else _tail_text(recording, 600),
                    )
                )

        if worker is not None:
            checks.append(("native_goal", "two native turns complete in one worker and its process group exits", *_goal_closed(worker)))
            count = served([plan.turn_id("goal")])
            checks.append(("goal_once", "the goal was submitted once", count == 1, f"goal responses={count}"))

        end = send(api, sid, plan.end, intent="auto")
        sends.append(end)
        ended = _wait(lambda: served([plan.turn_id("end")]) >= 1, REPLY_WAIT_S)
        checks.append(("freed", "a message after the steer still reaches the model (the session was freed)", ended, end.get("status", "")))
        if not ended:
            out["freed_diagnosis"] = host_view(api, sid)
    except _CellDone:
        pass
    except Exception as exc:  # noqa: BLE001 - becomes the cell's failure reason
        out["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        # Closing the terminal detaches a Codex bridge. End this test's
        # sessions first so the pass cleanup never has to kill the bridge.
        if provider == "codex" and mode == "helm":
            out.update(end_codex_sessions(pas, sorted(api.known_sessions)))
        if session is not None:
            session.close()
    out["sends"] = sends
    return finish_cell(out, checks, recording, started)


def run_steer_suite(specs: Sequence[CellSpec], **options: Any) -> list[dict[str, Any]]:
    """Run each steer cell in a pass of its own (``run_input_suite`` names the options)."""

    return run_input_suite(specs, planner=plan_steer_cell, runner=run_steer_cell_in, unmeasured="not_measurable", **options)


def run_input_suite(
    specs: Sequence[CellSpec],
    *,
    planner: Callable[[CellSpec], Any],
    runner: Callable[..., dict[str, Any]],
    unmeasured: str,  # the outcome of a cell its planner says cannot be measured
    engine: Path,
    longhouse_cli: Path | None = None,
    keep: bool = False,
    ready_timeout: float = 120.0,
    drivers: dict[str, ProviderDriver] | None = None,
    host_environment: dict[str, str] | None = None,
    engine_environment: dict[str, str] | None = None,
    log: Callable[[str], None] = lambda _m: None,
) -> list[dict[str, Any]]:
    """Run each cell in a pass of its own (one host, engine, HOME and scripted model per cell).

    ``TT_DUMP_REQUESTS_DIR`` names a fresh directory while a cell runs, so a scenario can read every model request it caused.
    """

    drivers = {**FAKE_PROVIDERS, **(drivers or PROVIDERS)}
    cli = longhouse_cli or (Path(shutil.which("longhouse")) if shutil.which("longhouse") else None)
    results: list[dict[str, Any]] = []
    for spec in specs:
        plan = planner(spec)
        row = {"cell": spec.key, "provider": spec.provider, "mode": spec.mode, "scenario": spec.scenario}
        if plan.not_measured:
            results.append({**row, "outcome": unmeasured, "reason": plan.not_measured})
            continue
        dump_dir = Path(tempfile.mkdtemp(prefix="tt-requests-"))
        previous = os.environ.get("TT_DUMP_REQUESTS_DIR")
        os.environ["TT_DUMP_REQUESTS_DIR"] = str(dump_dir)
        try:
            try:
                pas = build_pass(
                    [spec],
                    {spec.key: plan},
                    engine=engine,
                    cli=cli,
                    host_environment=host_environment,
                    engine_environment=engine_environment,
                    log=log,
                )  # type: ignore[dict-item]
            except Exception as exc:  # noqa: BLE001
                results.append({**row, "outcome": "fail", "reason": f"pass setup failed: {type(exc).__name__}: {exc}"})
                continue
            try:
                log(f"running {spec.key} {spec.scenario}")
                results.append(runner(pas, plan, ready_timeout=ready_timeout, drivers=drivers))
            finally:
                if keep:
                    shutil.copytree(dump_dir, pas.root / "model-requests", dirs_exist_ok=True)
                if previous:  # a caller collecting every request body (make prove --dump-requests) gets this cell's too
                    shutil.copytree(dump_dir, Path(previous) / spec.key.replace("/", "_"), dirs_exist_ok=True)
                stop_pass(pas, keep)
        finally:
            if previous is None:
                os.environ.pop("TT_DUMP_REQUESTS_DIR", None)
            else:
                os.environ["TT_DUMP_REQUESTS_DIR"] = previous
            shutil.rmtree(dump_dir, ignore_errors=True)
    return results


def render_steer(results: Sequence[dict[str, Any]]) -> str:
    lines = []
    for r in results:
        lines.append(f"{r['cell']}:{r['scenario']}  {r['outcome'].upper()}  {r.get('reason') or ''}".rstrip())
        for check in r.get("checks") or []:
            lines.append(f"  {'ok  ' if check['ok'] else 'FAIL'} {check['check']}: {check['detail']}")
    return "\n".join(lines)
