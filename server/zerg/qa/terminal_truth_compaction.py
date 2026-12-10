"""A real provider compaction shows on the served timeline as one compaction, with the provider's own numbers and summary.

``compaction`` (OpenCode Helm): the harness launches OpenCode through ``longhouse opencode`` against the scripted model,
with the model's context window declared (200k, 8k output) so OpenCode's own overflow rule can fire. Then, through the
app's input route:

1. a warm-up message;
2. ``/compact``: OpenCode writes a ``compaction`` part (``auto: false``) on a new user message and asks the model for a
   summary, which it stores as an assistant message ``summary: true`` whose ``parentID`` is that message;
3. a message the model answers with a tool call while reporting a nearly full context (195k prompt tokens). OpenCode
   compacts on its own mid-turn (``auto: true``), summarising with the first summary as its prior, then writes a
   synthetic "Continue if you have next steps" message and carries on; the model answers it and the turn ends;
4. a last message.

The scripted model holds each summary request behind a gate until the harness has seen the session's served state
(``presentation.primary``, what the web header, session list and phone read) say "Compacting context", then releases
it and checks the state moves on. OpenCode compacts inside its own ``busy`` status, so this is the bridge reading the
summary message on OpenCode's event stream. The cell records that stream (``opencode_events``) as evidence.

Each summary call reports its own token counts (input, cache read, output), so the served numbers are checked against
the provider's record, not against a constant. The cell reads OpenCode's own rows (``opencode.db``) and the served
workspace, and checks, per real compaction: one marker row and one summary row sharing the provider's key (the
requesting message id), the trigger, the numbers, the summary text, and that the mid-turn compaction neither ends the
user's turn (the session's current turn still starts at the person's prompt once the answer is served) nor shows
OpenCode's synthetic continuation as something the person typed.

Cursor is not a cell here: its CLI reaches only Cursor's servers, and the fake cursor-agent cannot produce a real
compaction (its store shape is checked against real stores instead; spec context-compaction.md).
"""

from __future__ import annotations

import contextlib
import json
import os
import secrets
import shutil
import sqlite3
import tempfile
import threading
import time
import urllib.request
from base64 import b64encode
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from pathlib import Path
from typing import Any

from zerg.qa.provider_sqlite import open_readonly
from zerg.qa.pty_session import ProviderPtySession
from zerg.qa.terminal_truth_command import CONTROL_WAIT_S
from zerg.qa.terminal_truth_command import _helm_argv
from zerg.qa.terminal_truth_command import _launched_session
from zerg.qa.terminal_truth_command import _send_action
from zerg.qa.terminal_truth_command import send_input
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_providers import FAKE_PROVIDERS
from zerg.qa.terminal_truth_providers import PROVIDERS
from zerg.qa.terminal_truth_providers import ProviderDriver
from zerg.qa.terminal_truth_providers import _version
from zerg.qa.terminal_truth_pty import COLUMNS
from zerg.qa.terminal_truth_pty import ROWS
from zerg.qa.terminal_truth_pty import _tail_text
from zerg.qa.terminal_truth_pty import _wait_ready
from zerg.qa.terminal_truth_scenarios import build_pass
from zerg.qa.terminal_truth_scenarios import stop_pass
from zerg.qa.terminal_truth_verdicts import CellSpec

SCENARIOS = ("compaction",)
PROVIDERS_MEASURED = frozenset({"opencode"})
STEP_WAIT_S = 90.0  # a message to the model request it should cause, through any compaction before it
SERVED_WAIT_S = 90.0  # the provider's rows to the served workspace
# The window declared for the scripted model: OpenCode compacts once a step's tokens reach context minus output.
CONTEXT_WINDOW = 200_000
OUTPUT_LIMIT = 8_000
# What each scripted call reports. The tool step crosses OpenCode's line (192k); the two summary calls report distinct
# input, cache and output counts so each served row can be checked against its own record.
OVERFLOW_USAGE = {"prompt_tokens": 195_000, "completion_tokens": 40}
MANUAL_SUMMARY_USAGE = {"prompt_tokens": 151_200, "cached_tokens": 150_000, "completion_tokens": 900}
AUTO_SUMMARY_USAGE = {"prompt_tokens": 61_000, "cached_tokens": 60_000, "completion_tokens": 700}
# OpenCode's own words (opencode 1.19 packages/core/src/session/compaction.ts buildPrompt, packages/opencode/src/session/
# compaction.ts): the first summary request, a summary request that carries an earlier summary, and the synthetic
# message an automatic compaction continues from.
FIRST_SUMMARY_PROMPT = "Create a new anchored summary"
PRIOR_SUMMARY_PROMPT = "<prior-summary>"
CONTINUE_TEXT = "Continue if you have next steps"
SUMMARY_HOLD_S = 120.0  # the gate's own timeout: the scripted model answers with a 504 after this
COMPACTING_WAIT_S = 60.0  # a compaction starting to the served state saying so, and its end to the state moving on


@dataclass
class CompactionPlan:
    spec: CellSpec
    nonce: str
    turns: list[dict[str, Any]] = field(default_factory=list)
    not_measured: str = ""

    def marker(self, name: str) -> str:
        return f"TT{name}{self.nonce}"

    def turn(self, name: str) -> str:
        return f"{self.spec.key}:{name}"

    def gate(self, name: str) -> str:
        return f"{name}-{self.nonce}"


def plan_compaction_cell(spec: CellSpec) -> CompactionPlan:
    plan = CompactionPlan(spec, secrets.token_hex(3))
    if spec.provider not in PROVIDERS_MEASURED or spec.mode != "helm":
        plan.not_measured = "the compaction scenario runs OpenCode Helm only (Cursor's CLI cannot reach the scripted model)"
        return plan
    m = plan.marker

    def summary(tag: str) -> str:
        return (
            f"## Objective\n- {m(tag)} keep the compaction check going\n\n## Important Details\n- (none)\n\n"
            "## Work State\n### Completed\n- warm-up answered\n\n### Active\n- (none)\n\n### Blocked\n- (none)\n\n"
            "## Next Move\n1. (none)\n\n## Relevant Files\n- (none)"
        )

    # The scripted model takes the first turn that matches; a summary request carries every earlier marker in its
    # conversation, so the summary turns come first and the warm-up last.
    plan.turns = [
        {
            "id": plan.turn("sum_auto"),
            "match": PRIOR_SUMMARY_PROMPT,
            "match_scope": "latest",
            "reply": summary("SUMB"),
            "usage": AUTO_SUMMARY_USAGE,
            "wait_gate": plan.gate("sum_auto"),
            "gate_timeout_s": SUMMARY_HOLD_S,
        },
        {
            "id": plan.turn("sum_manual"),
            "match": FIRST_SUMMARY_PROMPT,
            "match_scope": "latest",
            "reply": summary("SUMA"),
            "usage": MANUAL_SUMMARY_USAGE,
            "wait_gate": plan.gate("sum_manual"),
            "gate_timeout_s": SUMMARY_HOLD_S,
        },
        {"id": plan.turn("cont"), "match": CONTINUE_TEXT, "match_scope": "latest", "reply": f"{m('CONTOK')} carried on"},
        # Only if OpenCode did not compact: the tool result comes back and the turn ends here instead.
        {"id": plan.turn("tool_done"), "match": m("TOOLOUT"), "match_scope": "any_input", "reply": f"{m('TOOLOK')} no compaction"},
        {
            "id": plan.turn("auto"),
            "match": m("AUTO"),
            "match_scope": "latest",
            "tool_call": {"type": "shell", "command": f"echo {m('TOOLOUT')}"},
            "usage": OVERFLOW_USAGE,
        },
        {"id": plan.turn("end"), "match": m("END"), "match_scope": "latest", "reply": f"{m('ENDOK')} bye"},
        {"id": plan.turn("warm"), "match": m("RUTH"), "match_scope": "latest", "reply": f"{m('WARMOK')} ready"},
    ]
    return plan


def declare_context_window(home: Path) -> Path:
    """Give the scripted model a context window, so OpenCode's overflow rule can fire (no limit: it never compacts)."""

    config = home / ".config" / "opencode" / "opencode.json"
    value = json.loads(config.read_text())
    for provider in (value.get("provider") or {}).values():
        for model in (provider.get("models") or {}).values():
            model["limit"] = {"context": CONTEXT_WINDOW, "output": OUTPUT_LIMIT}
    config.write_text(json.dumps(value, indent=2))
    return config


def opencode_rows(home: Path) -> dict[str, list[dict[str, Any]]]:
    """OpenCode's own messages and parts under ``home``, in write order, without the text of ordinary replies."""

    out: dict[str, list[dict[str, Any]]] = {"messages": [], "parts": []}
    for db in sorted((home / ".local" / "share" / "opencode").glob("*.db")):
        with contextlib.suppress(sqlite3.Error), contextlib.closing(open_readonly(db)) as conn:
            for message_id, session_id, created, raw in conn.execute(
                "SELECT id, session_id, time_created, data FROM message ORDER BY time_created, id"
            ):
                with contextlib.suppress(ValueError, TypeError):
                    data = json.loads(raw)
                    keep = ("role", "parentID", "summary", "mode", "agent", "finish", "tokens", "error")
                    out["messages"].append(
                        {"id": message_id, "session_id": session_id, "time_created": created, **{k: data[k] for k in keep if k in data}}
                    )
            for part_id, message_id, created, raw in conn.execute(
                "SELECT id, message_id, time_created, data FROM part ORDER BY time_created, id"
            ):
                with contextlib.suppress(ValueError, TypeError):
                    data = json.loads(raw)
                    row = {"id": part_id, "message_id": message_id, "time_created": created, "type": data.get("type")}
                    for key in ("auto", "overflow", "tail_start_id", "synthetic", "metadata", "reason"):
                        if key in data:
                            row[key] = data[key]
                    if isinstance(data.get("text"), str):
                        row["text"] = data["text"][:400]
                    out["parts"].append(row)
    return out


def served_events(api: RuntimeApi, sid: str, *, limit: int = 1000) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """The served workspace's events, oldest first, and its session block."""

    status, body = api.get(f"/api/agents/sessions/{sid}/workspace?limit={limit}", timeout=30)
    if status != 200:
        return [], {"http_status": status, "body": body[:300]}
    payload = json.loads(body)
    events = [item["event"] for item in (payload.get("projection") or {}).get("items") or [] if isinstance(item.get("event"), dict)]
    return events, payload.get("session") or {}


def _brief(event: dict[str, Any]) -> dict[str, Any]:
    return {
        "id": event.get("id"),
        "role": event.get("role"),
        "interaction_kind": event.get("interaction_kind"),
        "content_text": (event.get("content_text") or "")[:240],
        "compaction": event.get("compaction"),
        "turn_end": event.get("turn_end"),
        "tool_name": event.get("tool_name"),
        "timestamp": event.get("timestamp"),
    }


def _seconds(stamp: str) -> float:
    return datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp()


class OpenCodeEventRecorder:
    """OpenCode's own event stream (``/global/event``, what the bridge reads), one line per event, as the cell's evidence."""

    def __init__(self, home: Path) -> None:
        self.home = home
        self.events: list[dict[str, Any]] = []
        self.error = ""
        self._started = time.monotonic()
        self._thread = threading.Thread(target=self._run, daemon=True)

    def start(self) -> OpenCodeEventRecorder:
        self._thread.start()
        return self

    def _bridge_state(self) -> dict[str, Any] | None:
        for path in sorted(self.home.rglob("opencode-server/*.json")):
            with contextlib.suppress(OSError, ValueError):
                value = json.loads(path.read_text())
                if value.get("server_url") and value.get("password"):
                    return value
        return None

    def _run(self) -> None:
        state = self._bridge_state()
        if state is None:
            self.error = "no OpenCode bridge state"
            return
        auth = b64encode(f"{state.get('username') or 'opencode'}:{state['password']}".encode()).decode()
        request = urllib.request.Request(
            f"{state['server_url']}/global/event", headers={"Authorization": f"Basic {auth}", "Accept-Encoding": "identity"}
        )
        # Ends when the cell closes OpenCode, which closes the stream.
        try:
            with urllib.request.urlopen(request, timeout=600) as response:  # noqa: S310 - loopback OpenCode server
                for raw in response:
                    line = raw.decode("utf-8", errors="replace").strip()
                    if line.startswith("data:"):
                        with contextlib.suppress(ValueError):
                            self._record(json.loads(line[5:].strip()))
        except Exception as exc:  # noqa: BLE001 - evidence only
            self.error = f"{type(exc).__name__}: {exc}"

    def _record(self, event: dict[str, Any]) -> None:
        payload = event.get("payload") or event
        kind = payload.get("type")
        if kind in ("sync", "message.part.delta", "plugin.added", "server.heartbeat"):
            return
        props = payload.get("properties") or {}
        part = props.get("part") or {}
        info = props.get("info") or {}
        status = props.get("status")
        row: dict[str, Any] = {"t": round(time.monotonic() - self._started, 3), "type": kind}
        for key, value in (
            ("session", props.get("sessionID") or part.get("sessionID") or info.get("sessionID")),
            ("status", status.get("type") if isinstance(status, dict) else None),
            ("part", part.get("type")),
            ("auto", part.get("auto")),
            ("role", info.get("role")),
            ("summary", info.get("summary") if isinstance(info.get("summary"), bool) else None),
            ("finished", bool((info.get("time") or {}).get("completed")) if info else None),
        ):
            if value is not None:
                row[key] = value
        self.events.append(row)


def served_primary(api: RuntimeApi, sid: str) -> dict[str, Any]:
    """What the web header, session list and phone read for the session now."""

    _events, block = served_events(api, sid, limit=1)
    state = block.get("session_state") or {}
    primary = (state.get("presentation") or {}).get("primary") or {}
    activity = state.get("activity") or {}
    return {"key": primary.get("key"), "label": primary.get("label"), "raw_kind": activity.get("raw_kind")}


def wait_primary(api: RuntimeApi, sid: str, done: Callable[[dict[str, Any]], bool], timeout: float) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    last: dict[str, Any] = {}
    while time.monotonic() < deadline:
        last = served_primary(api, sid)
        if done(last):
            break
        time.sleep(0.25)
    return last


def open_gate(pas: Any, gate: str) -> int:
    request = urllib.request.Request(f"{pas.model.endpoint}/_scripted_model/gates/{gate}/open", data=b"{}", method="POST")
    with contextlib.suppress(OSError), urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310 - loopback scripted model
        return response.status
    return 0


def compaction_checks(
    plan: CompactionPlan, raw: dict[str, list[dict[str, Any]]], events: list[dict[str, Any]], turn_after_auto: dict[str, Any]
) -> list[tuple[str, bool, str]]:
    """What a person should see for each compaction OpenCode recorded, judged from OpenCode's rows and the served events."""

    checks: list[tuple[str, bool, str]] = []
    markers = [p for p in raw["parts"] if p.get("type") == "compaction"]
    summaries = [m for m in raw["messages"] if m.get("role") == "assistant" and m.get("summary") is True]
    checks.append(
        (
            "OpenCode recorded two compactions: /compact (auto false), then its own (auto true)",
            [p.get("auto") for p in markers] == [False, True] and len(summaries) == 2,
            json.dumps({"markers": markers, "summaries": [s.get("parentID") for s in summaries]})[:400],
        )
    )
    compaction_rows = [e for e in events if e.get("interaction_kind") == "compaction_boundary" or e.get("compaction")]
    other_keys = {str((e.get("compaction") or {}).get("key")) for e in compaction_rows} - {str(p["message_id"]) for p in markers}
    checks.append(("no served compaction row outside OpenCode's compactions", not other_keys, json.dumps(sorted(other_keys))))
    for marker, tag, usage, trigger in zip(
        markers, ("SUMA", "SUMB"), (MANUAL_SUMMARY_USAGE, AUTO_SUMMARY_USAGE), ("manual", "auto"), strict=False
    ):
        key = str(marker["message_id"])
        name = f"{trigger} compaction {key}"
        rows = [e for e in compaction_rows if (e.get("compaction") or {}).get("key") == key]
        parts = sorted(str((e.get("compaction") or {}).get("part")) for e in rows)
        checks.append(
            (
                f"{name}: one marker and one summary row, folded by the provider's key",
                parts == ["marker", "summary"],
                json.dumps([_brief(e) for e in rows])[:600],
            )
        )
        served_marker = next((e["compaction"] for e in rows if e["compaction"].get("part") == "marker"), {})
        checks.append((f"{name}: the marker says {trigger}", served_marker.get("trigger") == trigger, json.dumps(served_marker)))
        record = next((m for m in summaries if m.get("parentID") == key), None)
        summary_row = next((e for e in rows if e["compaction"].get("part") == "summary"), None)
        if record is None or summary_row is None:
            checks.append((f"{name}: OpenCode's summary record and its served row", False, json.dumps({"record": record})[:300]))
            continue
        tokens = record.get("tokens") or {}
        cache = tokens.get("cache") or {}
        want = {
            "pre_tokens": int(tokens.get("input") or 0) + int(cache.get("read") or 0) + int(cache.get("write") or 0),
            "summary_tokens": int(tokens.get("output") or 0),
        }
        served = summary_row["compaction"]
        got = {k: served.get(k) for k in want}
        checks.append(
            (
                f"{name}: the served numbers are the summary record's (input + cache = before, output = summary), marked derived",
                got == want and "pre_tokens" in (served.get("derived") or []) and want["pre_tokens"] == usage["prompt_tokens"],
                json.dumps({"served": served, "record_tokens": tokens, "scripted": usage}),
            )
        )
        checks.append(
            (
                f"{name}: the summary text is served on the summary row",
                plan.marker(tag) in str(summary_row.get("content_text") or ""),
                str(summary_row.get("content_text") or "")[:160],
            )
        )
    # OpenCode's synthetic continuation after the automatic compaction is its own text, not the person's.
    typed = [e for e in events if e.get("role") == "user" and CONTINUE_TEXT in str(e.get("content_text") or "")]
    checks.append(
        (
            "OpenCode's synthetic continuation is not served as a message the person typed",
            not typed,
            json.dumps([_brief(e) for e in typed])[:400],
        )
    )
    # The mid-turn compaction must not end the person's turn: once the answer after it is served, the session's current
    # turn still starts at the person's prompt (a turn end at the summary, or the continuation read as a prompt, moves it).
    prompt = next((e for e in events if e.get("role") == "user" and plan.marker("AUTO") in str(e.get("content_text") or "")), None)
    started = turn_after_auto.get("turn_started_at")
    same = prompt is not None and started is not None and abs(_seconds(started) - _seconds(str(prompt.get("timestamp")))) < 0.002
    checks.append(
        (
            "the automatic compaction does not end the person's turn: the turn still starts at their prompt after the answer",
            same,
            json.dumps({"turn_started_at": started, "prompt_at": (prompt or {}).get("timestamp")}),
        )
    )
    return checks


def run_compaction_cell_in(pas: Any, plan: CompactionPlan, *, ready_timeout: float, drivers: dict[str, ProviderDriver]) -> dict[str, Any]:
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
    out["model_config"] = str(declare_context_window(pas.home))
    recording, timing = pas.root / f"terminal-{provider}-{spec.scenario}.raw", pas.root / f"terminal-{provider}-{spec.scenario}.timing"
    api = RuntimeApi(pas.host.url, pas.host.token, workspace=workspace, device_id=pas.host.device_id)
    session: ProviderPtySession | None = None
    checks: list[tuple[str, bool, str]] = []
    sends: list[dict[str, Any]] = []
    started = time.monotonic()

    def served(name: str) -> int:
        return pas.model.served_requests([plan.turn(name)])

    def wait_for(name: str, count: int = 1, timeout: float = STEP_WAIT_S) -> bool:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline and served(name) < count:
            time.sleep(0.5)
        return served(name) >= count

    def settle(timeout: float = 30.0) -> None:
        """Until OpenCode's newest assistant message is finished, so the next send starts at an idle session."""

        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            messages = opencode_rows(pas.home)["messages"]
            last = next((m for m in reversed(messages) if m.get("role") == "assistant"), None)
            if last is not None and last.get("finish") and last.get("finish") != "tool-calls":
                break
            time.sleep(0.5)
        time.sleep(2)

    sid: str | None = None
    recorder: OpenCodeEventRecorder | None = None

    try:
        driver = drivers[provider]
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
            sid = sid or _launched_session(api)
            if sid is not None:
                action = _send_action(api, sid)
                if (action or {}).get("state") == "available":
                    break
            time.sleep(0.5)
        checks.append(("the host offers send_input", (action or {}).get("state") == "available", json.dumps(action)[:240]))
        if sid is None or (action or {}).get("state") != "available":
            raise RuntimeError(f"the Runtime Host never offered send_input within {CONTROL_WAIT_S:.0f}s (session {sid})")
        out["session_id"] = sid
        recorder = OpenCodeEventRecorder(pas.home).start()

        sends.append(send_input(api, sid, f"{plan.marker('RUTH')} warm up"))
        checks.append(("a message from the app reaches the model", wait_for("warm"), sends[-1].get("status", "")))
        settle()

        def held_compaction(trigger: str, turn: str) -> None:
            """While the summary is held the served state says Compacting context; once released it moves on."""

            seen = wait_primary(api, sid, lambda p: p.get("key") == "compacting", COMPACTING_WAIT_S)
            out[f"{trigger}_compacting_state"] = seen
            checks.append(
                (
                    f"while OpenCode's {trigger} compaction is held, the served state says Compacting context",
                    seen.get("label") == "Compacting context",
                    json.dumps(seen),
                )
            )
            checks.append((f"the harness releases the {trigger} summary", open_gate(pas, plan.gate(turn)) == 200, plan.gate(turn)))
            checks.append((f"OpenCode's {trigger} summary request was the one held", wait_for(turn), ""))
            after = wait_primary(api, sid, lambda p: bool(p.get("key")) and p.get("key") != "compacting", COMPACTING_WAIT_S)
            out[f"{trigger}_after_state"] = after
            checks.append(
                (
                    f"after the {trigger} compaction, the served state no longer says compacting",
                    after.get("key") not in (None, "compacting"),
                    json.dumps(after),
                )
            )

        # Posted without following the receipt: the compaction is held open on purpose, and the receipt may wait for it.
        request_id = f"tt-{secrets.token_hex(5)}"
        status, body = api.post_raw(
            f"/api/sessions/{sid}/input", {"text": "/compact", "intent": "auto", "client_request_id": request_id}, browser=True
        )
        sends.append({"text": "/compact", "client_request_id": request_id, "http_status": status, "response": body[:600]})
        checks.append(("/compact is accepted from the app", status < 300 or '"delivery_unknown"' in body, f"http {status} {body[:200]}"))
        held_compaction("manual", "sum_manual")
        got, rows = api.get(f"/api/sessions/{sid}/inputs?client_request_id={request_id}", browser=True)
        receipt = ""
        with contextlib.suppress(ValueError, IndexError, AttributeError):
            found = json.loads(rows)[0] if got == 200 else {}
            receipt = str(found.get("delivery_status") or found.get("status") or "")
        checks.append(("the /compact receipt is not marked failed", bool(receipt) and receipt != "failed", receipt or f"http {got}"))
        settle()

        sends.append(send_input(api, sid, f"{plan.marker('AUTO')} run the check command"))
        checks.append(("the tool step reaches the model", wait_for("auto"), sends[-1].get("status", "")))
        held_compaction("automatic", "sum_auto")
        checks.append(
            ("OpenCode compacted on its own after the nearly full step", served("sum_auto") >= 1, f"tool_done={served('tool_done')}")
        )
        checks.append(("the turn carries on after the automatic compaction", wait_for("cont"), ""))
        settle()
        # The session's current turn once the answer after the compaction is served, before the next message.
        turn_after_auto: dict[str, Any] = {}
        deadline = time.monotonic() + SERVED_WAIT_S
        while time.monotonic() < deadline:
            events, session_block = served_events(api, sid)
            if any(plan.marker("CONTOK") in str(e.get("content_text") or "") for e in events):
                turn = (session_block.get("session_state") or {}).get("turn") or {}
                turn_after_auto = {"turn_started_at": turn.get("started_at"), "turn": turn}
                break
            time.sleep(1)
        out["turn_after_auto"] = turn_after_auto

        sends.append(send_input(api, sid, f"{plan.marker('END')} last message"))
        checks.append(("a message after the compactions reaches the model", wait_for("end"), sends[-1].get("status", "")))
        settle()

        raw = opencode_rows(pas.home)
        out["opencode_rows"] = raw
        wanted = sum(1 for p in raw["parts"] if p.get("type") == "compaction") * 2
        deadline = time.monotonic() + SERVED_WAIT_S
        events: list[dict[str, Any]] = []
        while time.monotonic() < deadline:
            events, out["served_session"] = served_events(api, sid)
            have = sum(1 for e in events if e.get("compaction"))
            if have >= wanted and any(plan.marker("ENDOK") in str(e.get("content_text") or "") for e in events):
                break
            time.sleep(2)
        out["served_events"] = [_brief(e) for e in events]
        checks += compaction_checks(plan, raw, events, turn_after_auto)
    except Exception as exc:  # noqa: BLE001 - becomes the cell's failure reason
        out["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        if recorder is not None:
            out["opencode_events"] = recorder.events
            out["opencode_events_error"] = recorder.error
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


def run_compaction_suite(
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
    """Run each compaction cell in a pass of its own (one host, engine, HOME and scripted model per cell)."""

    drivers = {**FAKE_PROVIDERS, **(drivers or PROVIDERS)}
    found_cli = shutil.which("longhouse")
    cli = longhouse_cli or (Path(found_cli) if found_cli else None)
    results: list[dict[str, Any]] = []
    for spec in specs:
        plan = plan_compaction_cell(spec)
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
                    {spec.key: plan},  # type: ignore[dict-item]
                    engine=engine,
                    cli=cli,
                    host_environment=host_environment,
                    engine_environment=engine_environment,
                    log=log,
                )
            except Exception as exc:  # noqa: BLE001
                results.append({**row, "outcome": "fail", "reason": f"pass setup failed: {type(exc).__name__}: {exc}"})
                continue
            try:
                log(f"running {spec.key} {spec.scenario}")
                results.append(run_compaction_cell_in(pas, plan, ready_timeout=ready_timeout, drivers=drivers))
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


def render_compaction(results: Sequence[dict[str, Any]]) -> str:
    lines = []
    for r in results:
        lines.append(f"{r['cell']}:{r['scenario']}  {r['outcome'].upper()}  {r.get('reason') or ''}".rstrip())
        for check in r.get("checks") or []:
            lines.append(f"  {'ok  ' if check['ok'] else 'FAIL'} {check['check']}: {check['detail']}")
    return "\n".join(lines)
