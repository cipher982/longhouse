"""Slash commands sent from a Longhouse client run in the provider exactly as if typed in its terminal.

``slash_command`` (Helm cells, and Console for the providers in ``CONSOLE_PROVIDERS``): the harness launches the provider through ``longhouse <provider>``, waits until the
Runtime Host offers ``send_input``, sends one warm-up message, then sends every case in the provider contract's
``slash_commands.cases`` (schemas/managed_providers.yml) through the app's own input route, one after the other, and
finally one more message. For each case:

- ``expect: refused``: the input fails with Longhouse's refusal (``was not sent``), and nothing reached the provider.
- ``expect: ran``: the input is delivered (not left queued: a command that opens no model turn must free the session at
  once, or the next case would wait), it took effect, and its text never reached the model as an ordinary message.
- ``literal: true``: the case is sent as ``//command args``, a message that starts with a slash. ``expect: text``: it is
  delivered and the model receives ``/command args``, exactly one slash dropped.
- ``mid_turn: true``: the case is sent while a turn is running. The harness first starts a turn the scripted model holds
  behind a gate, waits until the served state says the turn is running, then sends the command through the app's input
  route (in a Console cell too, where the app's Send enters a running turn); while the turn is still held, the send's
  own reply must say the provider ran it, as its own terminal does, not that it was queued for the turn's end.

"Took effect" is judged per case:

- ``ttcheck``: a custom command the harness writes where the provider reads its own (a ``.claude/commands`` file, an
  OpenCode command, a Pi prompt template, an Antigravity skill). It expands to a marker the scripted model must receive.
- any case whose args carry ``TTNAME``: the nonce-stamped name must be written somewhere in the provider's own files
  other than as the typed command itself (a session title, a thread name).
- other cases: delivery as a command (the send result names the command) is the check.

"Never reached the model as text": the scripted model dumps every request; no user message may contain the exact text
the harness sent.

A Console cell creates a Console session instead and sends each case as a Console turn (``POST .../turns``); a refusal
is that request failing with Longhouse's reason.

Cursor's CLI talks only to Cursor's servers, so its cell runs a fake cursor-agent (fake_cursor/cursor-agent) against the
scripted model, acting on what it is typed as Cursor's prompt does. That proves Longhouse's half (the exact command typed
at an idle prompt, the session freed after), not Cursor's own handling of the command (``--real-cursor`` does that).

``compacting_state`` (Claude, Codex and Pi Helm): after a warm-up message the harness sends ``/compact`` from Longhouse.
The scripted model holds the provider's summary request behind a gate, so the compaction lasts as long as the harness needs
to look: while it is held, the session's served state (``presentation.primary``, what the web header, session list and
phone read) must say "Compacting context" (key ``compacting``), from Claude's own PreCompact hook, Codex's
``contextCompaction`` item or Pi's ``session_before_compact`` event. Once the gate opens, the compaction row
(``compaction_boundary``) must land in the served timeline and the state must read Idle (``/compact`` opens no turn). The send itself is
answered while the compaction is still held: the provider has the command once it starts compacting, so the route must
accept it then and its receipt must read delivered while the summary is still held, not wait for the compaction to end.
Afterwards the receipt still reads delivered and the session is free: a message sent after the compaction reaches the
model. Pi keeps its most recent 20k tokens out of a compaction, so its cell sets ``compaction.keepRecentTokens`` to 1 in
the scratch HOME's settings, or a one-message session would have nothing to compact. OpenCode's runs in
``terminal_truth_compaction``.

``repeat_message`` (the cells in ``IDENTITY_LINK_CELLS``): the same words are sent twice
through the app's input route, the second after the first turn ended. Each send's receipt must link to a transcript
event of its own: text and time cannot tell the two apart (the server leaves a tie unlinked), so only a link by identity
passes. Each linked event must also be a user row in the provider's own transcript carrying the words (Claude's project
JSONL, Pi's and OMP's session entries), and the two rows must differ. Claude Helm then sends the same words twice more while a slow ``UserPromptSubmit`` hook (the
workspace's own settings, matching ``SLOW_PROMPT_MARKER``) holds Claude's prompt open past the Machine Agent's wait: the
first of them returns before its turn opens, so its response cannot name its row, and the second enters that open turn
before the first is linked, so text and time tie. Only the row the Machine Agent reports after the send returned links
it; it must be the Longhouse mod's row (``origin`` plugin ``longhouse``), and the second send must never take it.
"""

from __future__ import annotations

import contextlib
import json
import os
import re
import secrets
import shutil
import sqlite3
import tempfile
import time
import urllib.request
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from pathlib import Path
from typing import Any
from uuid import NAMESPACE_URL
from uuid import uuid5

from zerg.provider_contract.managed_provider_contract_manifest import slash_runs_mid_turn
from zerg.qa.provider_sqlite import open_readonly
from zerg.qa.pty_session import ProviderPtySession
from zerg.qa.terminal_truth_lanes import TRANSCRIPT_ROOTS
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_providers import ANTIGRAVITY_HELM_USER_ARGS
from zerg.qa.terminal_truth_providers import CODEX_HELM_FLAGS
from zerg.qa.terminal_truth_providers import CURSOR_HELM_USER_ARGS
from zerg.qa.terminal_truth_providers import FAKE_PROVIDERS
from zerg.qa.terminal_truth_providers import PROVIDERS
from zerg.qa.terminal_truth_providers import ProviderDriver
from zerg.qa.terminal_truth_providers import _version
from zerg.qa.terminal_truth_providers import real_cursor_home
from zerg.qa.terminal_truth_pty import COLUMNS
from zerg.qa.terminal_truth_pty import ROWS
from zerg.qa.terminal_truth_pty import _tail_text
from zerg.qa.terminal_truth_pty import _wait_ready
from zerg.qa.terminal_truth_scenarios import _create_console_session
from zerg.qa.terminal_truth_scenarios import build_pass
from zerg.qa.terminal_truth_scenarios import stop_pass
from zerg.qa.terminal_truth_verdicts import CellSpec

SCENARIOS = ("slash_command", "repeat_message", "compacting_state")
CONTRACTS = Path(__file__).resolve().parents[1] / "config" / "managed_provider_contracts.json"
CONTROL_WAIT_S = 90.0  # launch to the Runtime Host offering send_input
REPLY_WAIT_S = 60.0  # a message to its scripted reply in the model receipt
CASE_WAIT_S = 45.0  # a command to a delivered or failed receipt
EFFECT_WAIT_S = 30.0  # a delivered command to its effect
CUSTOM_COMMAND = "ttcheck"
# compacting_state: each provider's own summary instruction, which its compaction request carries and no other request
# does (Codex's is its local compaction prompt, used for a provider other than OpenAI's own).
COMPACT_REQUEST_MATCH = {
    "claude": "Your task is to create a detailed summary",
    "codex": "You are performing a CONTEXT CHECKPOINT COMPACTION",
    "pi": "You are a context summarization assistant",  # Pi's summarization system prompt
}
COMPACT_HOLD_S = 150.0  # the gate's own timeout: the scripted model answers with a 504 after this
COMPACT_SEEN_WAIT_S = 60.0  # /compact sent to the served state saying compacting
COMPACT_END_WAIT_S = 90.0  # the gate opened to the compaction row served and the state moved on
COMPACT_RECEIPT_WAIT_S = 10.0  # an accepted /compact to its receipt reading delivered, the summary still held
# Console cells: Codex runs a command through the app-server request its TUI sends, as Helm does. The other providers'
# contract cases are written for Helm (what their terminal reads), so their Console cells are not measured yet.
CONSOLE_PROVIDERS = frozenset({"codex"})


def input_event_id(session_id: str, client_request_id: str) -> str:
    """The row id the contract derives for a send, computed here, not imported.

    The verifier recomputes the documented formula (engine/src/input_identity.rs,
    zerg.services.session_input_links) so a shared bug cannot pass both sides.
    """

    return str(uuid5(NAMESPACE_URL, f"longhouse:input:{str(session_id).strip().lower()}:{client_request_id}"))


# The cells whose sends Longhouse links to their transcript events by identity (session_input_links), by provider and
# mode: repeat_message measures these. Every other cell falls back to text and time, which leaves a repeated message
# unlinked.
IDENTITY_LINK_CELLS: dict[str, frozenset[str]] = {
    "claude": frozenset({"helm", "console"}),
    "pi": frozenset({"helm"}),
    "omp": frozenset({"helm"}),
    "opencode": frozenset({"helm"}),
    "codex": frozenset({"helm", "console"}),
}
IDENTITY_LINK_PROVIDERS = frozenset(IDENTITY_LINK_CELLS)
LINK_WAIT_S = 60.0  # a delivered send to its receipt naming the event it became
# Claude Helm's queued sends: a prompt carrying this marker waits SLOW_PROMPT_S in a UserPromptSubmit hook, well past the
# Machine Agent's wait for its turn to open (ECHO_TURN_WAIT, 1.5 s), so its send returns before its row exists.
SLOW_PROMPT_MARKER = "TTSLOW"
SLOW_PROMPT_S = 8
LATE_LINK_WAIT_S = 120.0  # two slow-opening turns, one after the other, to both receipts naming their rows
# mid_turn cases: the held turn's gate outlasts CASE_WAIT_S, so a command left queued for the turn's end reads queued.
HOLD_TURN_S = 120.0
RUNNING_WAIT_S = 30.0  # the held message to the served state saying its turn is running
RUNNING_STATES = ("thinking", "executing")


@dataclass
class CommandPlan:
    spec: CellSpec
    nonce: str
    cases: list[dict[str, Any]] = field(default_factory=list)
    turns: list[dict[str, Any]] = field(default_factory=list)
    not_measured: str = ""

    @property
    def warm(self) -> str:
        return f"TTRUTH{self.nonce} warm up"

    @property
    def end(self) -> str:
        return f"TTEND{self.nonce} last message"

    @property
    def repeat(self) -> str:
        return f"TTREP{self.nonce} same words"

    @property
    def late_repeat(self) -> str:
        return f"TTREP{self.nonce} {SLOW_PROMPT_MARKER} same words again"

    @property
    def custom_marker(self) -> str:
        return f"TTCMD{self.nonce}"

    @property
    def compact_gate(self) -> str:
        return f"compact-{self.nonce}"

    @property
    def literal_marker(self) -> str:
        return f"TTLIT{self.nonce}"

    @property
    def hold(self) -> str:
        return f"TTHOLD{self.nonce} hold this turn"

    @property
    def hold_gate(self) -> str:
        return f"hold-{self.nonce}"

    def text_for(self, case: dict[str, Any]) -> str:
        args = str(case.get("args") or "").replace("TTNAME", f"TTNAME{self.nonce}").replace("TTGOAL", f"TTGOAL{self.nonce}")
        args = args.replace("TTLIT", self.literal_marker)
        slash = "//" if case.get("literal") else "/"
        return f"{slash}{case['command']} {args}".rstrip()

    def model_text_for(self, case: dict[str, Any]) -> str:
        """What the model must receive for a ``literal`` case: the text with one slash dropped."""

        return self.text_for(case)[1:]


def contract_slash_section(provider: str) -> dict[str, Any]:
    payload = json.loads(CONTRACTS.read_text(encoding="utf-8"))
    for item in payload["providers"]:
        if item["provider"] == provider:
            return dict(item.get("slash_commands") or {})
    return {}


def contract_cases(provider: str) -> list[dict[str, Any]]:
    return list(contract_slash_section(provider).get("cases") or [])


def sent_mid_turn(spec: CellSpec, case: dict[str, Any]) -> bool:
    """A ``mid_turn`` case goes into a held turn in the modes whose ``runs_mid_turn`` lists it; elsewhere it runs idle."""

    section = contract_slash_section(spec.provider)
    return bool(case.get("mid_turn")) and slash_runs_mid_turn(section, spec.mode, str(case["command"]), str(case.get("args") or ""))


def plan_command_cell(spec: CellSpec) -> CommandPlan:
    nonce = secrets.token_hex(3)
    if spec.scenario == "repeat_message":
        return plan_repeat_cell(spec, nonce)
    if spec.scenario == "compacting_state":
        return plan_compact_cell(spec, nonce)
    if spec.mode == "console" and spec.provider not in CONSOLE_PROVIDERS:
        return CommandPlan(
            spec, nonce, not_measured=f"the slash_command scenario runs Console cells for {', '.join(sorted(CONSOLE_PROVIDERS))} only"
        )
    if spec.mode not in ("helm", "console"):
        return CommandPlan(spec, nonce, not_measured="the slash_command scenario runs Helm and Console cells (Shadow has no input path)")
    plan = CommandPlan(spec, nonce, cases=contract_cases(spec.provider))
    scope = "any_user" if spec.provider == "antigravity" else "latest"
    # The scripted model takes the first turn that matches, and a later request carries the earlier markers in its
    # history, so the last message is listed first and the warm-up last.
    plan.turns = [
        {"id": f"{spec.key}:end", "match": f"TTEND{nonce}", "match_scope": scope, "reply": f"TTENDOK{nonce} bye"},
        {"id": f"{spec.key}:lit", "match": plan.literal_marker, "match_scope": scope, "reply": f"TTLITOK{nonce} noted"},
        {"id": f"{spec.key}:cmd", "match": plan.custom_marker, "match_scope": "any_user", "reply": f"TTCMDOK{nonce} done"},
        {"id": f"{spec.key}:warm", "match": f"TTRUTH{nonce}", "match_scope": scope, "reply": f"TTWARMOK{nonce} ready"},
    ]
    if any(sent_mid_turn(spec, case) for case in plan.cases):
        hold = {
            "id": f"{spec.key}:hold",
            "match": f"TTHOLD{nonce}",
            "match_scope": scope,
            "wait_gate": plan.hold_gate,
            "gate_timeout_s": HOLD_TURN_S,
            "reply": f"TTHOLDOK{nonce} done",
        }
        plan.turns.insert(len(plan.turns) - 1, hold)
    return plan


def plan_compact_cell(spec: CellSpec, nonce: str) -> CommandPlan:
    if spec.mode != "helm" or spec.provider not in COMPACT_REQUEST_MATCH:
        return CommandPlan(
            spec,
            nonce,
            not_measured="the compact scenario runs Claude, Codex and Pi Helm only (OpenCode's runs in the compaction scenario)",
        )
    plan = CommandPlan(spec, nonce)
    plan.turns = [
        {"id": f"{spec.key}:end", "match": f"TTEND{nonce}", "match_scope": "latest", "reply": f"TTENDOK{nonce} bye"},
        {
            "id": f"{spec.key}:compact",
            "match": COMPACT_REQUEST_MATCH[spec.provider],
            "match_scope": "any_text",
            "wait_gate": plan.compact_gate,
            "gate_timeout_s": COMPACT_HOLD_S,
            "reply": f"<analysis>The user sent a warm-up message.</analysis>\n<summary>TTSUM{nonce} The user sent a warm-up "
            "message and the assistant answered it. Nothing is pending.</summary>",
        },
        {"id": f"{spec.key}:warm", "match": f"TTRUTH{nonce}", "match_scope": "latest", "reply": f"TTWARMOK{nonce} ready"},
    ]
    return plan


def served_view(api: RuntimeApi, sid: str) -> dict[str, Any]:
    """The workspace a web or iOS client reads: the timeline rows and the served session state."""

    status, body = api.get(f"/api/timeline/sessions/{sid}/workspace", browser=True)
    if status != 200:
        return {"http_status": status}
    with contextlib.suppress(ValueError):
        value = json.loads(body)
        return value if isinstance(value, dict) else {}
    return {}


def served_primary(view: dict[str, Any]) -> dict[str, Any]:
    state = (view.get("session") or {}).get("session_state") or {}
    return (state.get("presentation") or {}).get("primary") or {}


def served_compaction_rows(view: dict[str, Any]) -> list[dict[str, Any]]:
    rows = []
    for item in (view.get("projection") or {}).get("items") or []:
        event = item.get("event") if isinstance(item, dict) else None
        if isinstance(event, dict) and event.get("interaction_kind") == "compaction_boundary":
            rows.append(event)
    return rows


def compact_checks(api: RuntimeApi, sid: str, plan: CommandPlan, pas: Any, sends: list[dict[str, Any]]) -> list[tuple[str, bool, str]]:
    """``/compact`` from the app: compacting while the provider waits on its summary, then the row, then not compacting."""

    checks: list[tuple[str, bool, str]] = []
    turn = f"{plan.spec.key}:compact"
    request_id = f"tt-{secrets.token_hex(5)}"
    # Posted without following the receipt: the compaction is held open on purpose, so the answer comes while it runs.
    status, body = api.post_raw(
        f"/api/sessions/{sid}/input", {"text": "/compact", "intent": "auto", "client_request_id": request_id}, browser=True
    )
    sends.append({"text": "/compact", "client_request_id": request_id, "http_status": status, "response": body[:600]})
    # The gate is still closed here, so a 2xx proves delivery did not wait for the compaction to end. Before the fix
    # the engine gave up after its grace and the route answered 503 "delivery_unknown".
    checks.append(("/compact is accepted from the app while the provider compacts", status < 300, f"http {status} {body[:200]}"))
    seen: dict[str, Any] = {}
    last: dict[str, Any] = {}
    deadline = time.monotonic() + COMPACT_SEEN_WAIT_S
    while time.monotonic() < deadline:
        view = served_view(api, sid)
        last = served_primary(view)
        if last.get("key") == "compacting":
            state = (view.get("session") or {}).get("session_state") or {}
            seen = {"primary": last, "activity": {k: (state.get("activity") or {}).get(k) for k in ("state", "raw_kind", "source")}}
            break
        time.sleep(0.5)
    checks.append(
        (
            "while the provider compacts, the served state says Compacting context",
            seen.get("primary", {}).get("label") == "Compacting context",
            json.dumps(seen or {"last_primary": last})[:400],
        )
    )
    # Still before the gate opens: the provider is compacting, so the command was delivered and the receipt says so now.
    held = ""
    deadline = time.monotonic() + COMPACT_RECEIPT_WAIT_S
    while time.monotonic() < deadline:
        held = compact_receipt(api, sid, request_id)
        if held in ("delivered", "failed"):
            break
        time.sleep(0.5)
    still_held = pas.model.served_requests([turn]) < 1
    checks.append(
        (
            "while the summary is still held, the /compact receipt reads delivered",
            held == "delivered" and still_held,
            f"{held or 'no receipt'}{'' if still_held else ' (the summary was already served)'}",
        )
    )
    opened = open_gate(pas, plan.compact_gate)
    checks.append(("the harness releases the summary", opened == 200, f"http {opened}"))
    deadline = time.monotonic() + REPLY_WAIT_S
    while time.monotonic() < deadline and pas.model.served_requests([turn]) < 1:
        time.sleep(0.5)
    served = pas.model.served_requests([turn])
    checks.append(("the provider's summary request was the one held at the gate", served >= 1, f"{served} request(s)"))
    rows: list[dict[str, Any]] = []
    deadline = time.monotonic() + COMPACT_END_WAIT_S
    while time.monotonic() < deadline:
        view = served_view(api, sid)
        rows, last = served_compaction_rows(view), served_primary(view)
        if rows and last.get("key") == "idle":
            break
        time.sleep(1)
    checks.append(
        (
            "the compaction row lands in the served timeline",
            bool(rows),
            json.dumps([{k: row.get(k) for k in ("interaction_kind", "content_text", "compaction")} for row in rows])[:400],
        )
    )
    checks.append(
        (
            # /compact opens no turn, so once it ends nothing is running: Idle, not "Working".
            "after it, the served state says Idle",
            last.get("key") == "idle",
            json.dumps(last)[:300],
        )
    )
    receipt = compact_receipt(api, sid, request_id)
    # The provider took the command and compacted: the receipt says delivered, never "delivering" or failed.
    checks.append(("after the compaction, the /compact receipt still reads delivered", receipt == "delivered", receipt or "no receipt"))
    # The compaction is over, so nothing may still hold the session for it: the next message reaches the model.
    end = send_input(api, sid, plan.end)
    sends.append(end)
    deadline = time.monotonic() + REPLY_WAIT_S
    while time.monotonic() < deadline and pas.model.served_requests([f"{plan.spec.key}:end"]) < 1:
        time.sleep(0.5)
    checks.append(
        (
            "a message after the compaction reaches the model (the session was freed)",
            pas.model.served_requests([f"{plan.spec.key}:end"]) >= 1,
            str(end.get("status") or ""),
        )
    )
    return checks


def served_activity(api: RuntimeApi, sid: str) -> str:
    state = (served_view(api, sid).get("session") or {}).get("session_state") or {}
    return str((state.get("activity") or {}).get("state") or "")


def open_gate(pas: Any, gate: str) -> int:
    with contextlib.suppress(OSError):
        request = urllib.request.Request(f"{pas.model.endpoint}/_scripted_model/gates/{gate}/open", data=b"{}", method="POST")
        with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310 - loopback scripted model
            return response.status
    return 0


def hold_a_turn(api: RuntimeApi, sid: str, plan: CommandPlan, sends: list[dict[str, Any]], *, console: bool) -> tuple[bool, str]:
    """Start a turn the scripted model holds at its gate, and wait until the served state says it is running."""

    held = send_console_turn(api, sid, plan.hold) if console else send_input(api, sid, plan.hold)
    sends.append(held)
    activity = ""
    deadline = time.monotonic() + RUNNING_WAIT_S
    while time.monotonic() < deadline:
        activity = served_activity(api, sid)
        if activity in RUNNING_STATES:
            break
        time.sleep(0.5)
    return activity in RUNNING_STATES, f"send={held.get('status')} activity={activity or 'none'}"


def release_the_turn(pas: Any, plan: CommandPlan) -> tuple[bool, str]:
    """Open the held turn's gate and wait for its reply, so the next case starts at an idle session."""

    opened = open_gate(pas, plan.hold_gate)
    turn = f"{plan.spec.key}:hold"
    deadline = time.monotonic() + REPLY_WAIT_S
    while time.monotonic() < deadline and pas.model.served_requests([turn]) < 1:
        time.sleep(0.5)
    served = pas.model.served_requests([turn])
    time.sleep(3)  # let the held turn end
    return opened == 200 and served >= 1, f"gate http {opened}, {served} reply(s)"


def compact_receipt(api: RuntimeApi, sid: str, request_id: str) -> str:
    """The delivery status of the send ``request_id`` names, as the app reads it ('' when there is none yet)."""

    got, inputs = api.get(f"/api/sessions/{sid}/inputs?client_request_id={request_id}", browser=True)
    with contextlib.suppress(ValueError, IndexError, AttributeError):
        found = json.loads(inputs)[0] if got == 200 else {}
        return str(found.get("delivery_status") or found.get("status") or "")
    return ""


def plan_repeat_cell(spec: CellSpec, nonce: str) -> CommandPlan:
    if spec.provider not in IDENTITY_LINK_PROVIDERS:
        return CommandPlan(
            spec, nonce, not_measured=f"{spec.provider} sends are linked by text and time, which cannot tell a repeated message apart"
        )
    if spec.mode not in IDENTITY_LINK_CELLS[spec.provider]:
        return CommandPlan(
            spec,
            nonce,
            not_measured=f"{spec.provider} {spec.mode} sends are linked by text and time, which cannot tell a repeated message apart",
        )
    plan = CommandPlan(spec, nonce)
    plan.turns = [{"id": f"{spec.key}:rep", "match": f"TTREP{nonce}", "match_scope": "latest", "reply": f"TTREPOK{nonce} noted"}]
    return plan


def transcript_user_rows(home: Path, provider: str, *, with_origin: bool = False) -> dict[str, str]:
    """Row id -> text of every user row in the provider's own transcripts under ``home``.

    Claude: the project JSONL rows by ``uuid``. Pi and OMP: the session file's message entries by ``id``. OpenCode: each
    user text part in its store, by the event id the contract derives for it (``opencode_part_event_id``). Codex: each user
    ``message`` response item in its rollouts, by ``line-<byte offset>``, the id the contract gives a rollout line.
    ``with_origin`` (Claude) keeps only rows the Longhouse mod submitted as the user's words (``origin`` plugin
    ``longhouse``).
    """

    rows: dict[str, str] = {}
    if provider == "opencode":
        return opencode_user_text_rows(home)
    if provider == "codex":
        return codex_user_rows(home)
    roots = {"claude": (".claude/projects",), "pi": TRANSCRIPT_ROOTS["pi"], "omp": TRANSCRIPT_ROOTS["omp"]}.get(provider, ())
    for root in roots:
        for path in sorted((home / root).rglob("*.jsonl")):
            with contextlib.suppress(OSError):
                for line in path.read_text(errors="replace").splitlines():
                    with contextlib.suppress(ValueError, AttributeError):
                        row = json.loads(line)
                        if provider == "claude":
                            row_id, message = row.get("uuid"), row.get("message") or {}
                            if row.get("type") != "user":
                                continue
                            origin = row.get("origin") or {}
                            if with_origin and not (
                                origin.get("kind") == "plugin" and origin.get("name") == "longhouse" and origin.get("asUser")
                            ):
                                continue
                        else:
                            row_id, message = row.get("id"), row.get("message") or {}
                            if row.get("type") != "message" or message.get("role") != "user":
                                continue
                        if not isinstance(row_id, str):
                            continue
                        content = message.get("content")
                        if isinstance(content, list):
                            content = "".join(str(block.get("text") or "") for block in content if isinstance(block, dict))
                        rows[row_id] = str(content or "")
    return rows


def opencode_part_event_id(session_id: str, part_id: str) -> str:
    """The event id the contract gives an OpenCode user text part, computed here, not imported.

    The documented formula (engine/src/opencode_db.rs ``stable_event_uuid``): uuid5(URL, "opencode:<session>:<part>:text").
    """

    return str(uuid5(NAMESPACE_URL, f"opencode:{session_id}:{part_id}:text"))


def opencode_user_text_rows(home: Path) -> dict[str, str]:
    """Event id -> text of every user text part in OpenCode's own store under ``home``."""

    rows: dict[str, str] = {}
    for db in sorted((home / ".local" / "share" / "opencode").glob("*.db")):
        with contextlib.suppress(sqlite3.Error), contextlib.closing(open_readonly(db)) as conn:
            for session_id, part_id, part_raw, message_raw in conn.execute(
                "SELECT part.session_id, part.id, part.data, message.data FROM part JOIN message ON message.id = part.message_id"
            ):
                with contextlib.suppress(ValueError, AttributeError, TypeError):
                    part, message = json.loads(part_raw), json.loads(message_raw)
                    if message.get("role") == "user" and part.get("type") == "text":
                        rows[opencode_part_event_id(str(session_id), str(part_id))] = str(part.get("text") or "")
    return rows


def codex_user_rows(home: Path, *, markers: dict[str, str] | None = None) -> dict[str, str]:
    """``line-<byte offset>`` -> text of every user message response item in the Codex rollouts under ``home``."""

    rows: dict[str, str] = {}
    for path in sorted((home / TRANSCRIPT_ROOTS["codex"][0]).rglob("*.jsonl")):
        with contextlib.suppress(OSError):
            offset = 0
            last_user = None
            for line in path.read_bytes().splitlines(keepends=True):
                start, offset = offset, offset + len(line)
                if markers is not None and last_user and b'"client_id"' in line:
                    with contextlib.suppress(ValueError, AttributeError):
                        row = json.loads(line)
                        payload = row.get("payload") or {}
                        if row.get("type") == "event_msg":
                            item = payload.get("item") or {}
                            if payload.get("type") == "item_completed" and item.get("type") == "UserMessage" and item.get("client_id"):
                                markers[item["client_id"]] = last_user
                            elif payload.get("type") == "user_message" and payload.get("client_id"):
                                markers[payload["client_id"]] = last_user
                if b'"role":"user"' not in line:
                    continue
                with contextlib.suppress(ValueError, AttributeError):
                    row = json.loads(line)
                    payload = row.get("payload") or {}
                    if row.get("type") == "response_item" and payload.get("type") == "message" and payload.get("role") == "user":
                        content = payload.get("content") or []
                        last_user = f"line-{start}"
                        rows[last_user] = "".join(str(block.get("text") or "") for block in content if isinstance(block, dict))
    return rows


def write_slow_prompt_hook(workspace: Path) -> Path:
    """A project ``UserPromptSubmit`` hook that holds a prompt carrying ``SLOW_PROMPT_MARKER`` for ``SLOW_PROMPT_S``.

    A person's own slow prompt hook does the same: Claude Code opens the turn, and writes its row, only after it.
    """

    settings = workspace / ".claude" / "settings.json"
    settings.parent.mkdir(parents=True, exist_ok=True)
    command = f"grep -q {SLOW_PROMPT_MARKER} && sleep {SLOW_PROMPT_S}; exit 0"
    settings.write_text(json.dumps({"hooks": {"UserPromptSubmit": [{"hooks": [{"type": "command", "command": command, "timeout": 30}]}]}}))
    return settings


def wait_for_links(api: RuntimeApi, sid: str, request_ids: list[str], timeout: float) -> dict[str, str | None]:
    linked: dict[str, str | None] = dict.fromkeys(request_ids)
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline and not all(linked.values()):
        for request_id in request_ids:
            linked[request_id] = linked[request_id] or receipt_event_id(api, sid, request_id)
        if not all(linked.values()):
            time.sleep(1)
    return linked


def receipt_event_id(api: RuntimeApi, sid: str, client_request_id: str) -> str | None:
    got, body = api.get(f"/api/sessions/{sid}/inputs?client_request_id={client_request_id}", browser=True)
    if got != 200:
        return None
    with contextlib.suppress(ValueError, IndexError, AttributeError):
        event_id = json.loads(body)[0].get("durable_event_id")
        return str(event_id) if event_id else None
    return None


def repeat_checks(
    api: RuntimeApi, sid: str, plan: CommandPlan, sends: list[dict[str, Any]], home: Path, served: Callable[[], int]
) -> list[tuple[str, bool, str]]:
    """Send the same words twice; each send must link to a transcript event of its own.

    Each check has to fail where text and time decide the link:
    * Console sends both turns back to back. Claude writes the derived id on the row itself.
      Codex writes it on the user message event following that row.
    * Helm sends one after the other (a second send while the first turn is ending races into a steer), and each
      send's own response has to name its row: the engine reads the row back before it answers, while ingest,
      the only other way to a link, comes after.
    """

    checks: list[tuple[str, bool, str]] = []
    console = plan.spec.mode == "console"
    if console:
        before = served()
        for attempt in range(2):
            sent = send_console_turn(api, sid, plan.repeat)
            sends.append(sent)
            checks.append(
                (f"send {attempt + 1} of the same words starts a turn", sent.get("status") == "delivered", str(sent.get("status")))
            )
        deadline = time.monotonic() + REPLY_WAIT_S
        while time.monotonic() < deadline and served() < before + 2:
            time.sleep(0.5)
        checks.append(("both sends reach the model", served() >= before + 2, f"{served() - before} model requests"))
    else:
        for attempt in range(2):
            before = served()
            sent = send_input(api, sid, plan.repeat)
            sends.append(sent)
            deadline = time.monotonic() + REPLY_WAIT_S
            while time.monotonic() < deadline and served() <= before:
                time.sleep(0.5)
            checks.append((f"send {attempt + 1} of the same words reaches the model", served() > before, str(sent.get("status"))))
            # A send the server parked (the session not yet seen idle) is delivered by the drain: the receipt must
            # name its row in the same write that settles it delivered, before any transcript batch could.
            parked = _response_outcome(sent) == "queued"
            named = (sent.get("receipt") or {}).get("durable_event_id") if parked else sent.get("answered_event_id")
            how = "its receipt names, as it is delivered," if parked else "its own response names"
            checks.append((f"send {attempt + 1}: {how} the transcript row it became", bool(named), str(named)))
            time.sleep(3)  # let the turn end, so the second send starts its own turn at an idle session
    request_ids = [str(sent.get("client_request_id") or "") for sent in sends[-2:]]
    linked = wait_for_links(api, sid, request_ids, LINK_WAIT_S)
    events = [linked[request_id] for request_id in request_ids]
    checks.append(("each send's receipt links to the transcript event it became", all(events), json.dumps(linked)))
    checks.append(("the two sends link to two different events", len({e for e in events if e}) == 2, json.dumps(events)))
    if all(events):
        rows = transcript_user_rows(home, plan.spec.provider)
        found = {event: rows.get(str(event)) for event in events}
        ok = all(text is not None and plan.repeat in text for text in found.values())
        checks.append(
            (f"each linked event is a user row in {plan.spec.provider}'s own transcript carrying the words", ok, json.dumps(found)[:400])
        )
    if console:
        derived = {request_id: input_event_id(sid, request_id) for request_id in request_ids}
        if plan.spec.provider == "codex":
            markers: dict[str, str] = {}
            codex_user_rows(home, markers=markers)
            derived = {request_id: markers.get(marker) for request_id, marker in derived.items()}
        ok = all(derived[request_id] and linked[request_id] == derived[request_id] for request_id in request_ids)
        checks.append(("each Console row carries the id Longhouse gave its turn", ok, json.dumps(derived)))
    elif plan.spec.provider == "claude":
        checks += late_repeat_checks(api, sid, plan, sends, home, served)
    return checks


def late_repeat_checks(
    api: RuntimeApi, sid: str, plan: CommandPlan, sends: list[dict[str, Any]], home: Path, served: Callable[[], int]
) -> list[tuple[str, bool, str]]:
    """Claude Helm: a send whose turn opens after its response, then the same words again while that turn is open.

    Send 3 returns before its turn opens (a slow prompt hook), so its response cannot name its row. Send 4, the same
    words a moment later, is taken into that open turn (as a steer, or queued behind it), and its receipt is delivered
    before send 3's row is linked: text and time see two receipts for one row and leave it unlinked. Only the row the
    Machine Agent reports after send 3 returned links it, and send 4 must never take it.
    """

    checks: list[tuple[str, bool, str]] = []
    before = served()
    late = send_input(api, sid, plan.late_repeat)
    again = send_input(api, sid, plan.late_repeat)
    sends += [late, again]
    deadline = time.monotonic() + REPLY_WAIT_S + 4 * SLOW_PROMPT_S
    while time.monotonic() < deadline and served() < before + 2:
        time.sleep(0.5)
    routed = {"send 3": late.get("status"), "send 4": again.get("status"), "send 4 intent": _response_intent(again)}
    checks.append(
        ("sends 3 and 4 of the same words, held by a slow prompt hook, both reach the model", served() >= before + 2, json.dumps(routed))
    )
    checks.append(
        (
            "send 3 returned before its turn opened (its response named no row)",
            not late.get("answered_event_id"),
            str(late.get("answered_event_id")),
        )
    )
    late_id, again_id = str(late.get("client_request_id") or ""), str(again.get("client_request_id") or "")
    linked = wait_for_links(api, sid, [late_id], LATE_LINK_WAIT_S)
    checks.append(("send 3's receipt links to the transcript event it became", bool(linked[late_id]), json.dumps(linked)))
    if linked[late_id]:
        rows = transcript_user_rows(home, "claude", with_origin=True)
        text = rows.get(str(linked[late_id]))
        checks.append(
            ("it is the row the Longhouse mod submitted with the words", text is not None and plan.late_repeat in text, str(text)[:200])
        )
    other = receipt_event_id(api, sid, again_id)
    checks.append(("send 4 never takes send 3's row", other is None or other != linked[late_id], json.dumps({again_id: other})))
    return checks


def _response_outcome(sent: dict[str, Any]) -> str | None:
    if sent.get("outcome") is not None:
        return str(sent["outcome"])
    with contextlib.suppress(ValueError, AttributeError, TypeError):
        return json.loads(str(sent.get("response") or "")).get("outcome")
    return None


def _response_intent(sent: dict[str, Any]) -> str | None:
    if sent.get("intent") is not None:
        return str(sent["intent"])
    with contextlib.suppress(ValueError, AttributeError, TypeError):
        return json.loads(str(sent.get("response") or "")).get("intent")
    return None


def write_custom_command(provider: str, workspace: Path, home: Path, marker: str) -> list[Path]:
    """Where each provider reads a command of the person's own; the body expands to ``marker``."""

    body = f"Reply with {marker} and nothing else.\n"
    targets: list[Path] = []
    if provider in ("claude", "omp"):  # OMP also discovers .claude/commands
        targets.append(workspace / ".claude" / "commands" / f"{CUSTOM_COMMAND}.md")
    if provider == "opencode":
        targets += [
            workspace / ".opencode" / "command" / f"{CUSTOM_COMMAND}.md",
            workspace / ".opencode" / "commands" / f"{CUSTOM_COMMAND}.md",
        ]
    if provider == "pi":  # project templates wait for project trust; the scratch HOME's own load at once
        targets.append(home / ".pi" / "agent" / "prompts" / f"{CUSTOM_COMMAND}.md")
    if provider == "antigravity":  # every skill is a /NAME command
        targets.append(workspace / ".agents" / "skills" / CUSTOM_COMMAND / "SKILL.md")
        body = f"---\nname: {CUSTOM_COMMAND}\ndescription: Terminal Truth check\n---\n{body}"
    for target in targets:
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_text(body)
    return targets


def keep_little_after_pi_compaction(home: Path) -> Path:
    """Pi summarizes only what lies beyond its most recent ``keepRecentTokens`` (20k by default), so a one-message session
    has nothing to compact and Pi answers "Nothing to compact". Keeping one token makes the warm-up summarizable."""

    settings = home / ".pi" / "agent" / "settings.json"
    current: dict[str, Any] = {}
    with contextlib.suppress(OSError, ValueError):
        loaded = json.loads(settings.read_text())
        current = loaded if isinstance(loaded, dict) else {}
    current["compaction"] = {**(current.get("compaction") or {}), "keepRecentTokens": 1}
    settings.parent.mkdir(parents=True, exist_ok=True)
    settings.write_text(json.dumps(current))
    return settings


def _helm_argv(pas: Any, provider: str, workspace: Path, binary: str) -> list[str]:
    argv = [str(pas.cli), provider, "--cwd", str(workspace), "--url", pas.proxy.url]
    if provider != "pi":  # `longhouse pi` takes no --token
        argv += ["--token", pas.host.token]
    argv += [f"--{provider}-bin", binary]
    if provider == "opencode":
        argv += ["--model", "longhouse-mock/mock-model"]
    if provider == "pi":
        argv += ["--provider", "longhouse-mock", "--model", "mock-model"]
    if provider == "codex":
        argv += list(CODEX_HELM_FLAGS)
    if provider == "antigravity":
        argv += list(ANTIGRAVITY_HELM_USER_ARGS)
    if provider == "cursor":
        argv += list(CURSOR_HELM_USER_ARGS)
    return argv


def _launched_session(api: RuntimeApi) -> str | None:
    ids = api.session_ids(fresh=True)
    return next((sid for sid in ids if sid in api.launched_sessions), None)


def cursor_store_messages(home: Path) -> list[tuple[int, str, str]]:
    """(row, role, text) for every message real Cursor stored under ``home``: what its model was sent and answered.

    Cursor keeps each chat in ``~/.cursor/chats/<workspace>/<chat>/store.db``; a message is a JSON blob with a role.
    """

    messages: list[tuple[int, str, str]] = []
    for db in sorted((home / ".cursor" / "chats").glob("*/*/store.db")):
        with contextlib.suppress(sqlite3.Error), contextlib.closing(sqlite3.connect(f"file:{db}?mode=ro", uri=True)) as conn:
            for row, data in conn.execute("SELECT rowid, data FROM blobs ORDER BY rowid"):
                with contextlib.suppress(ValueError, TypeError, AttributeError):
                    blob = json.loads(bytes(data))
                    content = blob.get("content")
                    if isinstance(content, list):
                        content = "".join(str(part.get("text") or "") for part in content if isinstance(part, dict))
                    messages.append((row, str(blob.get("role") or ""), str(content or "")))
    return messages


def cursor_turn_answered(home: Path, marker: str) -> bool:
    """Real Cursor sent a user message carrying ``marker`` to its model and stored the model's answer after it."""

    messages = cursor_store_messages(home)
    asked = [row for row, role, text in messages if role == "user" and marker in text]
    return bool(asked) and any(role == "assistant" and row > asked[0] for row, role, _ in messages)


def _bound_cursor_session(pas: Any, workspace: Path) -> str | None:
    """The session the Cursor launcher bound in ``workspace``.

    The host lists a session under its working directory once a transcript ties the two; real Cursor writes one during
    ``create-chat``, the fake does not. The launcher's binding claim names the session and the workspace directly.
    """

    probes = Path(pas.environment["LONGHOUSE_HOME"]) / "managed-local" / "cursor-helm" / "binding-probes"
    for path in sorted(probes.glob("*.json")) if probes.is_dir() else []:
        with contextlib.suppress(OSError, ValueError):
            claim = json.loads(path.read_text())
            # Pending until a hook from the launched Cursor fires, which real Cursor does only at the first prompt: the
            # session id is the launcher's either way, and the host judges send_input on its own.
            if Path(str(claim.get("cwd") or "")).resolve() == workspace.resolve() and claim.get("session_id"):
                return str(claim["session_id"])
    return None


def _send_action(api: RuntimeApi, sid: str) -> dict[str, Any] | None:
    status, body = api.get(f"/api/agents/sessions/{sid}/state-diagnostics")
    if status != 200:
        return None
    payload = json.loads(body)
    shadow = payload.get("shadow") if payload.get("served_path") == "canonical_session_detail" else None
    control = (shadow or {}).get("control") if isinstance(shadow, dict) else None
    actions = control.get("actions") if isinstance(control, dict) else None
    entry = actions.get("send_input") if isinstance(actions, dict) else None
    return entry if isinstance(entry, dict) else None


def send_input(api: RuntimeApi, sid: str, text: str) -> dict[str, Any]:
    """Send ``text`` through the app's input route and follow its receipt to delivered or failed.

    ``answered_event_id`` is the transcript row the route's own response already named for this send, if any.
    """

    request_id = f"tt-{secrets.token_hex(5)}"
    status, body = api.post_raw(
        f"/api/sessions/{sid}/input", {"text": text, "intent": "auto", "client_request_id": request_id}, browser=True
    )
    out: dict[str, Any] = {"text": text, "client_request_id": request_id, "http_status": status, "response": body[:600]}
    if status >= 300:
        out["status"] = "rejected"
        return out
    with contextlib.suppress(ValueError, AttributeError, TypeError):
        parsed = json.loads(body)
        if isinstance(parsed, dict):
            if parsed.get("outcome") is not None:
                out["outcome"] = parsed.get("outcome")
            if parsed.get("intent") is not None:
                out["intent"] = parsed.get("intent")
            if isinstance(parsed.get("command"), dict):
                # The provider's own answer for a command: whether it ran, and whether a model turn followed.
                out["command"] = parsed["command"]
            answered = [row for row in parsed.get("queued") or [] if row.get("client_request_id") == request_id]
            out["answered_event_id"] = answered[0].get("durable_event_id") if answered else None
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
    out["receipt"] = receipt
    return out


def send_console_turn(api: RuntimeApi, sid: str, text: str) -> dict[str, Any]:
    """Send ``text`` as a Console turn. Longhouse refuses a command before the turn starts, so a refusal is the request
    failing with its reason; an accepted turn counts as delivered."""

    request_id = f"tt-{secrets.token_hex(5)}"
    status, body = api.post_raw(f"/api/agents/sessions/{sid}/turns", {"message": text, "client_request_id": request_id})
    out: dict[str, Any] = {"text": text, "client_request_id": request_id, "http_status": status, "response": body[:600]}
    out["status"] = "delivered" if status < 300 else "rejected"
    if status >= 300:
        out["last_error"] = body[:600]
    return out


def _request_user_texts(dump_dir: Path) -> list[str]:
    from zerg.qa.scripted_model_server import _user_text

    texts: list[str] = []
    for path in sorted(dump_dir.glob("*.json")):
        with contextlib.suppress(ValueError, OSError):
            payload = json.loads(path.read_text()).get("payload") or {}
            texts += [str(t) for t in _user_text(payload)]
    return texts


def name_recorded(home: Path, marker: str, *, skip: Sequence[Path] = ()) -> str | None:
    """The provider's own file that stored ``marker`` as a name or title, or None.

    A text file counts only when the marker is the value of a name or title key (a transcript also records the typed
    command, which proves nothing). A binary store (OpenCode's SQLite) counts when it holds the marker at all: the
    typed text lives in its message rows as ``/rename ...``, so the bare marker without the command is checked too.
    Longhouse's own files never count.
    """

    keyed = re.compile(r'"(?:[A-Za-z_]*[Tt]itle|[A-Za-z_]*[Nn]ame)"\s*:\s*"' + re.escape(marker) + '"')
    for path in home.rglob("*"):
        if not path.is_file() or any(p in ("node_modules", ".npm", ".cache") or p.startswith(".longhouse") for p in path.parts):
            continue
        if "history" in path.name.lower():  # a prompt history records what was typed, not what it did
            continue
        if any(str(path).startswith(str(s)) for s in skip):
            continue
        with contextlib.suppress(OSError):
            if path.stat().st_size > 20_000_000:
                continue
            raw = path.read_bytes()
            if marker.encode() not in raw:
                continue
            data = raw.decode("utf-8", errors="replace")
            if keyed.search(data):
                return str(path.relative_to(home))
            if b"\0" in raw and data.replace(f" {marker}", "").count(marker) > 0:
                return f"{path.relative_to(home)} (binary store)"
    return None


def judge_case(
    plan: CommandPlan, case: dict[str, Any], sent: dict[str, Any], effect: str | None, user_texts: Sequence[str]
) -> tuple[bool, str]:
    text = sent["text"]
    expect = case.get("expect")
    if expect == "text":
        wanted = plan.model_text_for(case)
        got = any(wanted in t for t in user_texts)
        doubled = [t for t in user_texts if text in t]
        ok = sent.get("status") == "delivered" and got and not doubled
        return (
            ok,
            f"status={sent.get('status')} error={(sent.get('last_error') or '')[:200]} model_got={got} kept_both_slashes={len(doubled)}",
        )
    if expect == "refused":
        refused = sent.get("status") in ("failed", "rejected") and "was not sent" in json.dumps(sent)
        return refused, f"status={sent.get('status')} error={(sent.get('last_error') or sent.get('response') or '')[:240]}"
    as_text = leaked_as_text(case, text, user_texts)
    delivered = sent.get("status") == "delivered"
    ok = delivered and not as_text and (effect is not None or not _needs_effect(case))
    detail = f"status={sent.get('status')} error={(sent.get('last_error') or '')[:200]} effect={effect} as_text={len(as_text)}"
    return ok, detail


def leaked_as_text(case: dict[str, Any], text: str, user_texts: Sequence[str]) -> list[str]:
    """User messages that carried the command as text.

    A custom command is meant to reach the model: the provider expands it (Claude also labels it
    ``<command-name>/ttcheck</command-name>``), and its effect check needs the expansion's marker, which plain
    ``/ttcheck`` text would not carry. So only a built-in command counts here.
    """

    if case.get("command") == CUSTOM_COMMAND:
        return []
    return [t for t in user_texts if text in t]


def _needs_effect(case: dict[str, Any]) -> bool:
    return case.get("command") == CUSTOM_COMMAND or "TTNAME" in str(case.get("args") or "")


def run_command_cell_in(
    pas: Any, plan: CommandPlan, dump_dir: Path, *, ready_timeout: float, drivers: dict[str, ProviderDriver]
) -> dict[str, Any]:
    spec = plan.spec
    provider = spec.provider
    binary = pas.binaries[provider]
    out: dict[str, Any] = {
        "cell": spec.key,
        "provider": provider,
        "mode": spec.mode,
        "scenario": spec.scenario,
        "nonce": plan.nonce,
        "provider_version": _version(binary),
        "engine_version": _version(str(pas.engine)),
    }
    workspace = pas.root / "w" / provider / f"{spec.mode}-{plan.nonce}"
    workspace.mkdir(parents=True)
    out["custom_command_files"] = [str(p) for p in write_custom_command(provider, workspace, pas.home, plan.custom_marker)]
    if spec.scenario == "repeat_message" and provider == "claude" and spec.mode == "helm":
        out["slow_prompt_hook"] = str(write_slow_prompt_hook(workspace))
    if spec.scenario == "compacting_state" and provider == "pi":
        out["pi_settings"] = str(keep_little_after_pi_compaction(pas.home))
    recording, timing = pas.root / f"terminal-{provider}-{spec.scenario}.raw", pas.root / f"terminal-{provider}-{spec.scenario}.timing"
    api = RuntimeApi(pas.host.url, pas.host.token, workspace=workspace, device_id=pas.host.device_id)
    session: ProviderPtySession | None = None
    checks: list[tuple[str, bool, str]] = []
    started = time.monotonic()
    sends: list[dict[str, Any]] = []
    real_cursor = provider == "cursor" and real_cursor_home() is not None
    if real_cursor:
        out["provider_note"] = "real cursor-agent against Cursor's servers: proves Cursor's own command handling"
    elif provider == "cursor":
        out["provider_note"] = "fake cursor-agent on the scripted model: proves what Longhouse types, not Cursor's own command handling"
        pas.provider_environments[provider]["FAKE_CURSOR_INPUT_LOG"] = str(pas.root / f"{provider}-input.jsonl")

    def model_got(turn: str, marker: str) -> bool:
        if real_cursor:
            return cursor_turn_answered(pas.home, marker)
        return pas.model.served_requests([f"{spec.key}:{turn}"]) >= 1

    def user_texts() -> list[str]:
        if real_cursor:
            return [text for _, role, text in cursor_store_messages(pas.home) if role == "user"]
        return _request_user_texts(dump_dir)

    console = spec.mode == "console"

    def send(sid: str, text: str) -> dict[str, Any]:
        return send_console_turn(api, sid, text) if console else send_input(api, sid, text)

    sid: str | None = None
    try:
        driver = drivers[provider]
        if console:
            sid = str(_create_console_session(api, provider, pas.shipper.machine_name, workspace)["session_id"])
            api.pinned_sessions = [sid]
            checks.append(("a Console session is created", True, sid))
        else:
            session = ProviderPtySession.start(
                argv=_helm_argv(pas, provider, workspace, binary),
                cwd=workspace,
                env=pas.provider_environments[provider],
                terminal_path=recording,
                timing_path=timing,
                rows=ROWS,
                columns=COLUMNS,
            )
            _wait_ready(session, recording, timing, driver.ready_text, ready_timeout, driver.answers)
            action: dict[str, Any] | None = None
            waited = time.monotonic()
            while time.monotonic() < waited + CONTROL_WAIT_S and session.alive():
                sid = sid or (_bound_cursor_session(pas, workspace) if provider == "cursor" else _launched_session(api))
                if sid is not None:
                    action = _send_action(api, sid)
                    if (action or {}).get("state") == "available":
                        break
                time.sleep(0.5)
            checks.append(("the host offers send_input", (action or {}).get("state") == "available", json.dumps(action)[:240]))
            if sid is None or (action or {}).get("state") != "available":
                raise RuntimeError(f"the Runtime Host never offered send_input within {CONTROL_WAIT_S:.0f}s (session {sid})")
        assert sid is not None
        out["session_id"] = sid
        if spec.scenario == "repeat_message":
            checks += repeat_checks(api, sid, plan, sends, pas.home, lambda: pas.model.served_requests([f"{spec.key}:rep"]))
        elif spec.scenario == "compacting_state":
            warm = send(sid, plan.warm)
            sends.append(warm)
            deadline = time.monotonic() + REPLY_WAIT_S
            while time.monotonic() < deadline and not model_got("warm", f"TTRUTH{plan.nonce}"):
                time.sleep(0.5)
            checks.append(("a message from the app reaches the model", model_got("warm", f"TTRUTH{plan.nonce}"), warm.get("status", "")))
            time.sleep(3)  # let the warm turn end: /compact runs at an idle prompt
            checks += compact_checks(api, sid, plan, pas, sends)
        else:
            # A real model takes a bare marker as a task and starts running tools, which stop at Cursor's approval prompt.
            ask = " Reply with the single word OK. Do not use any tools." if real_cursor else ""
            warm = send(sid, plan.warm + ask)
            sends.append(warm)
            deadline = time.monotonic() + REPLY_WAIT_S
            while time.monotonic() < deadline and not model_got("warm", f"TTRUTH{plan.nonce}"):
                time.sleep(0.5)
            checks.append(("a message from the app reaches the model", model_got("warm", f"TTRUTH{plan.nonce}"), warm.get("status", "")))
            time.sleep(3)  # let the warm turn end so every command starts at an idle session

            for case in plan.cases:
                text = plan.text_for(case)
                mid_turn = sent_mid_turn(spec, case)
                if mid_turn:
                    ok, detail = hold_a_turn(api, sid, plan, sends, console=console)
                    checks.append(("a message from the app starts a turn the model holds", ok, detail))
                # The app's Send, which enters a running Console turn; a Console turn start would wait for it to end.
                sent = send_input(api, sid, text) if mid_turn else send(sid, text)
                sends.append(sent)
                if mid_turn:
                    # The held turn has not been answered, so a command the provider says it ran ran inside it.
                    # Delivered alone is not enough: a provider that queues the command until it is idle (in its own
                    # memory) still acknowledges it.
                    still_held = pas.model.served_requests([f"{spec.key}:hold"]) < 1
                    reply = sent.get("command") or {}
                    checks.append(
                        (
                            f"{text} runs while the turn runs, not queued for its end",
                            sent.get("status") == "delivered" and reply.get("ran") is True and still_held,
                            f"status={sent.get('status')} outcome={sent.get('outcome')} command={json.dumps(reply)} "
                            f"turn_still_held={still_held}",
                        )
                    )
                    # Every reader (a reload, another device) sees the answer the sender saw: the receipt keeps it.
                    stored = (sent.get("receipt") or {}).get("command") or {}
                    checks.append(
                        (
                            f"{text}'s receipt keeps the provider's answer",
                            bool(reply) and stored == reply,
                            f"receipt command={json.dumps(stored)}",
                        )
                    )
                    ok, detail = release_the_turn(pas, plan)
                    checks.append(("the held turn ends once the model answers", ok, detail))
                effect: str | None = None
                if sent.get("status") == "delivered" and case.get("expect") == "text":
                    deadline = time.monotonic() + REPLY_WAIT_S
                    while time.monotonic() < deadline and not any(plan.model_text_for(case) in t for t in user_texts()):
                        time.sleep(0.5)
                    time.sleep(3)  # let the literal's turn end so the next case starts at an idle session
                if sent.get("status") == "delivered" and case.get("expect") == "ran":
                    deadline = time.monotonic() + EFFECT_WAIT_S
                    while time.monotonic() < deadline:
                        if case.get("command") == CUSTOM_COMMAND:
                            effect = "custom command expanded for the model" if model_got("cmd", plan.custom_marker) else None
                        elif "TTNAME" in str(case.get("args") or ""):
                            effect = name_recorded(pas.home, f"TTNAME{plan.nonce}", skip=(dump_dir, pas.root / "w"))
                        else:
                            effect = "delivered as a command"
                        if effect:
                            break
                        time.sleep(1)
                sent["effect"] = effect
                ok, detail = judge_case(plan, case, sent, effect, user_texts())
                checks.append((f"{text} ({case.get('expect')})", ok, detail))
                time.sleep(2)

            end = send(sid, plan.end + ask)
            sends.append(end)
            deadline = time.monotonic() + REPLY_WAIT_S
            while time.monotonic() < deadline and not model_got("end", f"TTEND{plan.nonce}"):
                time.sleep(0.5)
            checks.append(
                (
                    "a message after the commands still reaches the model (the session was freed)",
                    model_got("end", f"TTEND{plan.nonce}"),
                    end.get("status", ""),
                )
            )
            texts = user_texts()
            leaked = [plan.text_for(c) for c in plan.cases if leaked_as_text(c, plan.text_for(c), texts)]
            checks.append(
                ("no command reached the model as text", not leaked, f"leaked: {leaked}" if leaked else f"{len(texts)} user texts checked")
            )
    except Exception as exc:  # noqa: BLE001 - becomes the cell's failure reason
        out["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        if session is not None:
            session.close()
    out["checks"] = [{"check": name, "ok": ok, "detail": detail} for name, ok, detail in checks]
    out["sends"] = sends
    failed = next(((name, detail) for name, ok, detail in checks if not ok), None)
    out["outcome"] = "pass" if failed is None and "error" not in out and checks else "fail"
    if out["outcome"] == "fail":
        out["first_failed_stage"] = failed[0] if failed else "harness"
        out["reason"] = "; ".join(x for x in (out.get("error"), f"{failed[0]}: {failed[1]}" if failed else None) if x)
        if recording.exists():
            out["last_screen"] = _tail_text(recording)
    out["cell_wall_s"] = time.monotonic() - started
    return out


def run_command_suite(
    specs: Sequence[CellSpec],
    *,
    engine: Path,
    longhouse_cli: Path | None = None,
    keep: bool = False,
    ready_timeout: float = 120.0,
    drivers: dict[str, ProviderDriver] | None = None,
    host_environment: dict[str, str] | None = None,
    engine_environment: dict[str, str] | None = None,
    log: Callable[[str], None] = lambda _m: None,
) -> list[dict[str, Any]]:
    """Run each slash_command cell in a pass of its own (one host, engine, HOME and scripted model per cell)."""

    drivers = {**FAKE_PROVIDERS, **(drivers or PROVIDERS)}
    cli = longhouse_cli or (Path(shutil.which("longhouse")) if shutil.which("longhouse") else None)
    results: list[dict[str, Any]] = []
    for spec in specs:
        plan = plan_command_cell(spec)
        row = {"cell": spec.key, "provider": spec.provider, "mode": spec.mode, "scenario": spec.scenario}
        if plan.not_measured:
            results.append({**row, "outcome": "not_measured", "reason": plan.not_measured})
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
                results.append(run_command_cell_in(pas, plan, dump_dir, ready_timeout=ready_timeout, drivers=drivers))
            finally:
                if keep:
                    shutil.copytree(dump_dir, pas.root / "model-requests", dirs_exist_ok=True)
                stop_pass(pas, keep)
        finally:
            if previous is None:
                os.environ.pop("TT_DUMP_REQUESTS_DIR", None)
            else:
                os.environ["TT_DUMP_REQUESTS_DIR"] = previous
            shutil.rmtree(dump_dir, ignore_errors=True)
    return results


def render_command(results: Sequence[dict[str, Any]]) -> str:
    lines = []
    for r in results:
        lines.append(f"{r['cell']}:{r['scenario']}  {r['outcome'].upper()}  {r.get('reason') or ''}".rstrip())
        for check in r.get("checks") or []:
            lines.append(f"  {'ok  ' if check['ok'] else 'FAIL'} {check['check']}: {check['detail']}")
    return "\n".join(lines)
