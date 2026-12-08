#!/usr/bin/env python3
"""Live Claude Helm lifecycle proof through the stock Longhouse facade.

Launches stock ``claude`` through ``longhouse claude``. Foreground work starts
from the native terminal, as it does in an interactive Helm session; idle send,
active-turn steer, abort, and terminate all use the Runtime Host. The oracles
judge Claude's own transcript turn boundaries (``system/turn_duration``), not
the requests Longhouse sent.

A Longhouse send must reach Claude as the owner's own words: with Claude Code
2.1.287 and later the Machine Agent submits it through Longhouse's Claude Code
mod, so the transcript records an ordinary user turn, never a channel message
Claude Code labels "NOT from your user". An abort must also stop the command
the turn was running, as Esc does.

``--negative-control claude_steer_after_turn``, ``claude_interrupt_noop`` or
``claude_owner_input_via_channel`` runs the same scenario against a Machine
Agent built with the ``qa-fault-injection`` feature. The steer fault delivers
the steer only after the active turn has ended, the shape of a queued
follow-up; the interrupt fault reports success without stopping anything; the
owner-input fault sends the owner's message through the channel instead of the
mod. The targeted oracle must then fail with a typed code and a receipt must
show the fault fired; anything else is inconclusive or a broken oracle.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import shlex
import shutil
import sys
import tempfile
import time
import uuid
from collections.abc import Callable
from pathlib import Path
from typing import Any

from zerg.qa.answer_markers import any_marker_answered
from zerg.qa.claude_live_session_support import ScenarioError
from zerg.qa.claude_live_session_support import api_json
from zerg.qa.claude_live_session_support import api_json_tolerant
from zerg.qa.claude_live_session_support import claude_launch_environment
from zerg.qa.claude_live_session_support import close_session
from zerg.qa.claude_live_session_support import failed_session_close_receipt
from zerg.qa.claude_live_session_support import isolation_paths
from zerg.qa.claude_live_session_support import launch_claude_session
from zerg.qa.claude_live_session_support import open_turn_waited_on
from zerg.qa.claude_live_session_support import scanner_visible_claude_binary
from zerg.qa.claude_live_session_support import start_machine_and_shipper
from zerg.qa.claude_live_session_support import transcript_rows as _transcript_rows
from zerg.qa.claude_live_session_support import turn_bounds as _turn_bounds
from zerg.qa.claude_live_session_support import user_prompt_contains as _user_prompt_contains
from zerg.qa.claude_live_session_support import wait_until
from zerg.qa.claude_live_session_support import write_claude_cleanup_aggregate
from zerg.qa.claude_live_session_support import write_json
from zerg.qa.live_session_toolkit import prepare_claude_profile
from zerg.qa.live_session_toolkit import qualification_secrets
from zerg.qa.live_session_toolkit import secret_scan
from zerg.qa.live_session_toolkit import wait_pid_dead
from zerg.qa.managed_claude_live import transcript_lookup_id
from zerg.qa.model_compliance import attach
from zerg.qa.model_compliance import noncompliance_entry
from zerg.qa.producer_shell import Producer
from zerg.qa.producer_shell import Run
from zerg.qa.provider_artifacts import now as now_iso
from zerg.qa.resume_assurance import ProducerRegistration
from zerg.qa.resume_assurance import execution_variant_key
from zerg.qa.wait_kind import FIELD as WAITED_ON_FIELD
from zerg.qa.wait_kind import LONGHOUSE_ENGINE
from zerg.qa.wait_kind import LONGHOUSE_INGEST
from zerg.qa.wait_kind import PROVIDER_TURN
from zerg.qa.wait_kind import RUNTIME_HOST
from zerg.qa.wait_kind import declared as declared_wait
from zerg.qa.wait_kind import expired
from zerg.qa.wait_kind import failure_fields

_SCENARIO_ID = "claude_helm_lifecycle"
_ARTIFACT_KIND = "claude_helm_lifecycle_result"
NEGATIVE_CONTROLS = {
    # fault -> the assertion it must break, and the failure codes that count as caught
    "claude_steer_after_turn": ("claude_helm_steer_active", frozenset({"steer_delivered_as_followup", "steer_did_not_change_course"})),
    "claude_interrupt_noop": ("claude_helm_abort_native", frozenset({"abort_did_not_stop_turn"})),
    "claude_owner_input_via_channel": ("claude_helm_owner_send_is_user_input", frozenset({"owner_send_not_user_input"})),
}

ASSERTIONS = (
    "claude_helm_launch_registration",
    "claude_helm_send_idle",
    "claude_helm_owner_send_is_user_input",
    "claude_helm_steer_active",
    "claude_helm_abort_native",
    "claude_helm_abort_stops_tool",
    "claude_helm_terminate_owned",
)
_VARIANTS = tuple(
    execution_variant_key(provider="claude", assertion_id=item, scenario_id=_SCENARIO_ID, variant=None) for item in ASSERTIONS
)

REGISTRATION = ProducerRegistration(
    producer_id="claude.helm_lifecycle.v1",
    producer_revision=5,
    scenario_id=_SCENARIO_ID,
    # 14: a control whose run raised before a verdict says so (producer_shell): whether its fault had fired, and that
    # its preconditions were not evaluated.
    scenario_revision=15,
    assertion_cells=tuple((item, None) for item in ASSERTIONS),
    providers=("claude",),
    # Claude on macOS keeps credentials in the desktop Keychain; a relocated
    # HOME there raises Keychain dialogs. The factory qualifies Linux.
    platforms=("linux",),
    architectures=("x86_64", "aarch64"),
    modes=("helm",),
    evidence_classes=("live_token",),
    observed_activity=(
        "stock_longhouse_claude_helm_launch",
        "remote_send_reply_archived",
        "remote_send_recorded_as_user_turn",
        "steer_landed_in_target_turn",
        "aborted_turn_followed_by_completed_turn",
        "aborted_turn_command_stopped",
        "remote_terminate_provider_dead",
    ),
    acquisition_methods=("staged_release", "observed_install"),
    credential_binding_ids=("claude_provider_token", "runtime_host_control"),
    sandbox_policy="provider-qualification-bwrap-v3",
    network_policy="shared_provider_egress",
    required_artifacts=(
        "transcript_shipper_receipt",
        "session_launch_receipt",
        "lifecycle_report",
        "session_close_receipt",
        "cleanup_receipt",
    ),
    required_cleanup=("claude_helm_process_exited",),
    implementation="server/zerg/qa/claude_helm_lifecycle.py",
    oracle_source="server/zerg/qa/claude_helm_lifecycle.py",
    oracle_entrypoint="steer_landed_in_turn",
    executable_module="zerg.qa.claude_helm_lifecycle",
    required_executables=("longhouse", "longhouse-engine"),
    observation_scope="scenario",
)


# --- Oracles over Claude's native transcript rows ---------------------------


def _assistant_texts(rows: list[dict[str, Any]]) -> list[str]:
    texts: list[str] = []
    for row in rows:
        message = row.get("message") if isinstance(row.get("message"), dict) else {}
        if row.get("type") != "assistant" or not isinstance(message.get("content"), list):
            continue
        texts.extend(
            str(block.get("text") or "") for block in message["content"] if isinstance(block, dict) and block.get("type") == "text"
        )
    return texts


def _bash_commands(rows: list[dict[str, Any]]) -> list[str]:
    commands: list[str] = []
    for row in rows:
        message = row.get("message") if isinstance(row.get("message"), dict) else {}
        if row.get("type") != "assistant" or not isinstance(message.get("content"), list):
            continue
        for block in message["content"]:
            if isinstance(block, dict) and block.get("type") == "tool_use" and isinstance(block.get("input"), dict):
                commands.append(str(block["input"].get("command") or ""))
    return commands


_STEER_HOOK_ATTACHMENTS = frozenset({"hook_additional_context", "hook_blocking_error", "hook_stopped_continuation"})


def _steer_delivered(row: dict[str, Any], marker: str) -> bool:
    """A steer reaches Claude as a prompt or through the session's lifecycle hook.

    While a turn runs, the Machine Agent delivers the steer only through the
    PostToolUse hook, or the Stop hook that keeps the turn going, because Claude
    Code frames channel messages as untrusted external data.
    """

    if _user_prompt_contains(row, marker):
        return True
    attachment = row.get("attachment") if isinstance(row.get("attachment"), dict) else {}
    if row.get("type") == "attachment" and attachment.get("type") in _STEER_HOOK_ATTACHMENTS:
        return marker in json.dumps(attachment, ensure_ascii=False)
    if row.get("type") == "user" and row.get("isMeta") is True:
        return marker in json.dumps((row.get("message") or {}).get("content"), ensure_ascii=False)
    return False


def _first_index(rows: list[dict[str, Any]], predicate: Callable[[dict[str, Any]], bool], offset: int = 0) -> int | None:
    index = next((position for position, row in enumerate(rows) if predicate(row)), None)
    return None if index is None else index + offset


def _row_texts(row: dict[str, Any]) -> list[str]:
    return _assistant_texts([row])


def _row_bash_commands(row: dict[str, Any]) -> list[str]:
    return _bash_commands([row])


def steer_row_linked(receipts: object) -> dict[str, Any]:
    """Did the steer's send receipt link to the transcript row it became?

    The steer reaching Claude is not enough: a Stop-hook steer whose row the
    parser missed reached Claude every time, yet no row showed it and the
    client placed the send above the reply Claude wrote first (2026-12-08).
    """

    rows = receipts if isinstance(receipts, list) else []
    receipt = rows[0] if rows and isinstance(rows[0], dict) else {}
    event_id = receipt.get("durable_event_id")
    return {"steer_row_linked": bool(event_id), "steer_row_event_id": event_id or None}


def steer_landed_in_turn(
    rows: list[dict[str, Any]],
    *,
    prompt_marker: str,
    steer_marker: str,
    steered_marker: str,
    done_marker: str,
    later_step_command: str,
) -> dict[str, Any]:
    """Did a steer change the course of the turn it was aimed at?

    A queued follow-up is the shape this must reject: Claude finishes the
    original turn as asked, then answers the steer text in a new turn. Seeing
    the steered marker somewhere later proves nothing.
    """

    bounds = _turn_bounds(rows, prompt_marker)
    if bounds is None:
        return {"passed": False, "failure_code": "steer_target_prompt_missing"}
    start, end = bounds
    if end is None:
        return {"passed": False, "failure_code": "steer_target_turn_never_completed"}
    turn, after = rows[start : end + 1], rows[end + 1 :]
    # Row positions within the turn, so the verdict can say whether the steer
    # arrived before the work it was meant to stop.
    steer_index = _first_index(turn[1:], lambda row: _steer_delivered(row, steer_marker), offset=1)
    later_step_index = _first_index(turn, lambda row: any(later_step_command in command for command in _row_bash_commands(row)))
    # Answered, not quoted: a model explaining that it skipped the done marker
    # names it without finishing the task (7f7ec6163).
    done_index = _first_index(turn, lambda row: any_marker_answered(_row_texts(row), done_marker))
    steer_in_turn = steer_index is not None
    steered_here = any(steered_marker in text for text in _assistant_texts(turn))
    # The model-compliance claim needs the steer answered, not merely mentioned.
    steer_answered = any_marker_answered(_assistant_texts(turn), steered_marker)
    later_step_ran = later_step_index is not None
    finished_original = done_index is not None
    continuations = [index for index in (later_step_index, done_index) if index is not None]
    steer_preceded_continuation = steer_index is not None and bool(continuations) and all(steer_index < index for index in continuations)
    steered_elsewhere = any(_steer_delivered(row, steer_marker) for row in after) or any(
        steered_marker in text for text in _assistant_texts(after)
    )
    if steer_in_turn and steered_here and not later_step_ran and not finished_original:
        failure = None
    elif steered_elsewhere and not steer_in_turn:
        failure = "steer_delivered_as_followup"
    elif later_step_ran or finished_original:
        failure = "steer_did_not_change_course"
    else:
        failure = "steer_marker_missing"
    return {
        "passed": failure is None,
        "failure_code": failure,
        "steer_delivered_in_target_turn": steer_in_turn,
        "steered_in_target_turn": steered_here,
        "steered_in_later_turn": steered_elsewhere,
        "later_step_ran_in_target_turn": later_step_ran,
        "original_task_finished": finished_original,
        "steer_preceded_continuation": steer_preceded_continuation,
        "steer_answered_in_target_turn": steer_answered,
    }


def claude_steer_noncompliance(verdict: dict[str, Any]) -> dict[str, Any] | None:
    """The steer reached the target turn, Claude answered it, and then the original task went on anyway."""

    if verdict.get("failure_code") != "steer_did_not_change_course":
        return None
    if not (
        verdict.get("steer_delivered_in_target_turn") is True
        and verdict.get("steer_answered_in_target_turn") is True
        and verdict.get("steer_preceded_continuation") is True
    ):
        return None
    return noncompliance_entry(
        "steer_answered_then_original_task_continued",
        steer_delivered_in_target_turn=True,
        steer_answered_in_target_turn=True,
        steer_preceded_continuation=True,
    )


def abort_stopped_turn(
    rows: list[dict[str, Any]],
    *,
    prompt_marker: str,
    forbidden_marker: str,
    interrupted_at: float,
    tool_seconds: float,
    recovery_marker: str | None = None,
) -> dict[str, Any]:
    """Did the interrupt end the active turn early, stopping the work?

    The turn's long tool runs for ``tool_seconds``. A no-op interrupt lets it
    finish and the model then produces ``forbidden_marker``; a real one ends the
    turn well before the tool could have completed, and nothing new runs after.
    ``forbidden_marker`` only counts against the abort when the long tool
    actually completed: a killed tool also "finishes", and a literal-minded
    model says the promised reply anyway.

    With ``recovery_marker`` the verdict also requires the session to survive
    the interrupt: a later turn prompted with that marker must complete and
    answer with it. An interrupt that stops the turn by breaking the session
    is not an abort.
    """

    bounds = _turn_bounds(rows, prompt_marker)
    if bounds is None:
        return {"passed": False, "failure_code": "abort_target_prompt_missing"}
    start, end = bounds
    if end is None:
        return {"passed": False, "failure_code": "abort_did_not_stop_turn", "turn_completed": False}
    turn = rows[start : end + 1]
    said_forbidden = any_marker_answered(_assistant_texts(turn), forbidden_marker)
    # The promised reply is only evidence of a failed abort when the long tool
    # actually completed: the prompt says "when it finishes, reply <marker>".
    # A killed tool returns an error result, and a literal-minded model (Haiku
    # 4.5, verified 2026-09-17: tool killed at 3.7s with exit 144, marker
    # emitted 1.7s later, turn ended) treats that as "finished" and says it
    # anyway. Counting that as a failed abort tests the model's wrap-up prose,
    # not whether Longhouse stopped the work -- the early-stop and
    # nothing-ran-after signals below carry that, and the interrupt_noop
    # negative control proves they do.
    tool_completed = any(_successful_tool_result(row) for row in turn)
    forbidden = said_forbidden and tool_completed
    ended_at = _timestamp(rows[end])
    stop_latency = None if ended_at is None else round(ended_at - interrupted_at, 3)
    # A turn that ended BEFORE the interrupt was sent proves nothing about the
    # interrupt: negative latency satisfied `< tool_seconds / 2` and certified a
    # model that simply finished first. That is its own failure, not an abort.
    ended_before_interrupt = stop_latency is not None and stop_latency < 0
    early = stop_latency is not None and 0 <= stop_latency < tool_seconds / 2
    # A killed tool alone is not a stop: the model can read the failure and
    # carry on with more tools. Nothing may execute after the interrupt.
    # Any tool the model STARTS after the interrupt is continued work, whether
    # or not it succeeds: a model that retries a killed command until it gives
    # up was never stopped. The killed tool's own error result arrives after
    # the interrupt by construction, so it is not counted -- only a new
    # tool_use, or a tool that succeeded after the interrupt.
    # A tool row without a timestamp must not silently drop out of this count.
    # Claude omits timestamps on many rows, so position alone cannot say which
    # side of the interrupt one sits on -- but once a TIMESTAMPED row in this
    # turn is already past the interrupt, every later row is too. Counting those
    # closes the hole where an untimestamped tool started after the interrupt
    # vanished from the count and certified the abort.
    tools_after = 0
    passed_interrupt = False
    for row in turn:
        stamp = _timestamp(row)
        if stamp is not None and stamp > interrupted_at:
            passed_interrupt = True
        if not (_successful_tool_result(row) or _started_tool(row)):
            continue
        after = stamp > interrupted_at if stamp is not None else passed_interrupt
        if after:
            tools_after += 1
    failure = None if (not forbidden and early and tools_after == 0) else "abort_did_not_stop_turn"
    if ended_before_interrupt:
        failure = "abort_turn_ended_before_interrupt"
    following_completed = None
    if recovery_marker is not None:
        later = rows[end + 1 :]
        recovery = _turn_bounds(later, recovery_marker)
        following_completed = bool(
            recovery is not None
            and recovery[1] is not None
            and any(recovery_marker in text for text in _assistant_texts(later[recovery[0] : recovery[1] + 1]))
        )
        if failure is None and not following_completed:
            failure = "abort_following_turn_missing"
    return {
        "passed": failure is None,
        "failure_code": failure,
        "forbidden_reply_produced": said_forbidden,
        "forbidden_reply_after_completed_tool": forbidden,
        "long_tool_completed": tool_completed,
        "turn_stop_latency_seconds": stop_latency,
        "stopped_before_tool_could_finish": early,
        "tools_executed_after_interrupt": tools_after,
        "following_turn_completed": following_completed,
    }


# Origins Claude Code delivers without its "NOT from your user" framing: a
# message typed at the terminal, and a mod's prompt submitted as the user's own
# words (`$.prompt.submit({ asUser: true })`). Every other origin -- the channel
# among them -- reaches the model as outside input.
_CHANNEL_WRAPPER_MARKERS = ("<channel", "NOT from your user")


# The mod's name in engine/assets/claude-mod/.claude-plugin/plugin.json.
LONGHOUSE_MOD_NAME = "longhouse"


def _row_origin_is_user(row: dict[str, Any]) -> bool:
    origin = row.get("origin") if isinstance(row.get("origin"), dict) else {}
    kind = origin.get("kind")
    return kind == "human" or (kind == "plugin" and origin.get("name") == LONGHOUSE_MOD_NAME and origin.get("asUser") is True)


def owner_send_is_user_input(rows: list[dict[str, Any]], *, prompts: list[str]) -> dict[str, Any]:
    """Did every Longhouse send reach Claude as the owner's own words?

    Each prompt the Runtime Host sent must open a turn with an ordinary user
    message: not meta, no channel wrapper, the owner's text verbatim, and an
    origin Claude Code delivers unlabelled. A channel message fails this
    (origin ``channel``, text inside ``<channel>``), whatever the model then did
    with it.
    """

    if not prompts:
        return {"passed": False, "failure_code": "owner_send_not_attempted"}
    checked: list[dict[str, Any]] = []
    for prompt in prompts:
        row = next((row for row in rows if row.get("type") == "user" and _user_prompt_contains(row, prompt)), None)
        if row is None:
            checked.append({"prompt": prompt, "found": False})
            continue
        content = str((row.get("message") or {}).get("content") or "")
        checked.append(
            {
                "prompt": prompt,
                "found": True,
                "origin": row.get("origin"),
                "is_meta": row.get("isMeta") is True,
                "verbatim": content.strip() == prompt,
                "wrapped": any(marker in content for marker in _CHANNEL_WRAPPER_MARKERS),
                "origin_is_user": _row_origin_is_user(row),
            }
        )
    if not all(item["found"] for item in checked):
        return {"passed": False, "failure_code": "owner_send_row_missing", "sends": checked}
    user_input = all(item["origin_is_user"] and item["verbatim"] and not item["wrapped"] and not item["is_meta"] for item in checked)
    return {
        "passed": user_input,
        "failure_code": None if user_input else "owner_send_not_user_input",
        "sends": checked,
    }


def processes_matching(marker: str) -> list[dict[str, Any]]:
    """Live processes whose command line holds ``marker`` (this probe excluded)."""

    import subprocess

    listing = subprocess.run(["ps", "-A", "-o", "pid=,args="], capture_output=True, text=True, check=False).stdout
    found = []
    for line in listing.splitlines():
        pid, _, command = line.strip().partition(" ")
        if marker in command and pid.isdigit() and int(pid) != os.getpid():
            found.append({"pid": int(pid), "command": command[:200]})
    return found


def abort_stopped_tool(survivors: list[dict[str, Any]], *, seconds_waited: float) -> dict[str, Any]:
    """Esc ends the turn and kills the command it was running; so must an abort.

    A turn ended with ``$.turn.abort`` alone leaves its running Bash command
    alive as a background shell, which later finishes and starts a turn of its
    own. The command's process must be gone shortly after the abort.
    """

    return {
        "passed": not survivors,
        "failure_code": None if not survivors else "aborted_command_still_running",
        "surviving_processes": survivors,
        "seconds_waited": seconds_waited,
    }


def _started_tool(row: dict[str, Any]) -> bool:
    """Did the model start a tool call in this row?"""

    message = row.get("message") if isinstance(row.get("message"), dict) else {}
    content = message.get("content")
    return (
        row.get("type") == "assistant"
        and isinstance(content, list)
        and any(isinstance(block, dict) and block.get("type") == "tool_use" for block in content)
    )


def _successful_tool_result(row: dict[str, Any]) -> bool:
    message = row.get("message") if isinstance(row.get("message"), dict) else {}
    content = message.get("content")
    return (
        row.get("type") == "user"
        and isinstance(content, list)
        and any(isinstance(block, dict) and block.get("type") == "tool_result" and block.get("is_error") is not True for block in content)
    )


def _timestamp(row: dict[str, Any]) -> float | None:
    raw = row.get("timestamp")
    if not isinstance(raw, str):
        return None
    from datetime import datetime

    try:
        return datetime.fromisoformat(raw.replace("Z", "+00:00")).timestamp()
    except ValueError:
        return None


# What proves each phase was reached and its verdict decided: the phase writes its
# record, with a boolean ``passed``, only once it ran. An errored run reports
# verdicts only for these (failed_results.reached_only), each judged on its own
# record, so a step the run never reached is absent rather than False.
REACHED_MARKERS: dict[str, tuple[str, ...]] = {
    "claude_helm_launch_registration": ("lifecycle.launch_registration.passed",),
    "claude_helm_send_idle": ("lifecycle.send_idle.passed",),
    "claude_helm_owner_send_is_user_input": ("lifecycle.owner_send_user_input.passed",),
    "claude_helm_steer_active": ("lifecycle.steer_active.passed",),
    "claude_helm_abort_native": ("lifecycle.abort_native.passed",),
    "claude_helm_abort_stops_tool": ("lifecycle.abort_stops_tool.passed",),
    "claude_helm_terminate_owned": ("lifecycle.terminate_owned.passed",),
}


def lifecycle_assertions(lifecycle: dict[str, Any], *, completed: bool, cleanup_ok: bool) -> dict[str, bool]:
    def held(key: str) -> bool:
        value = lifecycle.get(key)
        return isinstance(value, dict) and value.get("passed") is True

    return {
        "claude_helm_launch_registration": held("launch_registration"),
        "claude_helm_send_idle": held("send_idle"),
        "claude_helm_owner_send_is_user_input": held("owner_send_user_input"),
        "claude_helm_steer_active": completed and held("steer_active"),
        "claude_helm_abort_native": completed and held("abort_native"),
        "claude_helm_abort_stops_tool": completed and held("abort_stops_tool"),
        "claude_helm_terminate_owned": completed and held("terminate_owned") and cleanup_ok,
    }


# The lifecycle record each targeted assertion is judged on, and the phases that
# must have held first for a caught fault to mean anything.
_NEGATIVE_CONTROL_RECORDS: dict[str, tuple[str, tuple[str, ...]]] = {
    "claude_helm_owner_send_is_user_input": ("owner_send_user_input", ("launch_registration",)),
    "claude_helm_steer_active": ("steer_active", ("launch_registration", "send_idle")),
    "claude_helm_abort_native": ("abort_native", ("launch_registration", "send_idle", "steer_active")),
}


def negative_control_record(lifecycle: dict[str, Any], fault: str) -> dict[str, Any]:
    key, _preconditions = _NEGATIVE_CONTROL_RECORDS[NEGATIVE_CONTROLS[fault][0]]
    record = lifecycle.get(key)
    return record if isinstance(record, dict) else {}


def negative_control_verdict(lifecycle: dict[str, Any], *, fault: str, fault_receipt: dict[str, Any] | None) -> dict[str, Any]:
    """Pass only when the injected fault fired and its target oracle caught it."""

    target, caught_codes = NEGATIVE_CONTROLS[fault]
    key, preconditions = _NEGATIVE_CONTROL_RECORDS[target]
    observed = lifecycle.get(key) if isinstance(lifecycle.get(key), dict) else {}
    fault_fired = isinstance(fault_receipt, dict) and fault_receipt.get("fault") == fault
    preconditions_held = all(isinstance(lifecycle.get(item), dict) and lifecycle[item].get("passed") is True for item in preconditions)
    if not fault_fired or not preconditions_held or not observed:
        status = "inconclusive"
    elif observed.get("passed") is False and observed.get("failure_code") in caught_codes:
        status = "pass"
    else:
        status = "fail"
    return {
        "status": status,
        "fault": fault,
        "fault_fired": fault_fired,
        "preconditions_held": preconditions_held,
        "target_assertion": target,
        "target_failure_code": observed.get("failure_code"),
    }


# --- Live scenario ------------------------------------------------------------


def _channel_state(home: Path, session_id: str) -> dict[str, Any]:
    path = home / ".claude" / "channels" / "longhouse" / "sessions" / f"{session_id}.json"
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return {}
    return payload if isinstance(payload, dict) else {}


def _fault_receipt(home: Path, session_id: str) -> dict[str, Any] | None:
    path = home / ".claude" / "channels" / "longhouse" / "sessions" / f"{session_id}.qa-fault.json"
    try:
        payload = json.loads(path.read_text(encoding="utf-8"))
    except (OSError, ValueError):
        return None
    return payload if isinstance(payload, dict) else None


def _served_state(api_url: str, token: str, session_id: str) -> dict[str, Any]:
    payload = api_json_tolerant(api_url, token, f"sessions/{session_id}/state-diagnostics")
    shadow = payload.get("shadow") if isinstance(payload, dict) and payload.get("served_path") == "canonical_session_detail" else None
    return shadow if isinstance(shadow, dict) else {}


LEASE_LOST_AFTER_INTERRUPT = "send_input_lease_lost_after_interrupt"


def lease_waited_on(*, interrupt_accepted: bool) -> str | None:
    """What a wait for the send_input lease was blocked on, for failure classing.

    Before any interrupt the lease is the Runtime Host's to grant, so a timeout
    is a wait that got no verdict. After an accepted interrupt the session is
    alive and held the lease a moment earlier: the Runtime Host not offering it
    again is the product losing control, so no wait is declared and the failure
    carries the typed reason `LEASE_LOST_AFTER_INTERRUPT` instead.
    """
    return None if interrupt_accepted else RUNTIME_HOST


def _action_available(state: dict[str, Any], action: str) -> bool:
    actions = (state.get("control") or {}).get("actions") if isinstance(state.get("control"), dict) else None
    entry = actions.get(action) if isinstance(actions, dict) else None
    return isinstance(entry, dict) and entry.get("state") == "available"


def _hosted_assistant_texts(api_url: str, token: str, session_id: str) -> list[str]:
    payload = api_json_tolerant(api_url, token, f"sessions/{session_id}/events?context_mode=forensic&branch_mode=head&limit=100")
    events = payload.get("events") if isinstance(payload, dict) else None
    return [str(row.get("content_text") or "") for row in events or [] if isinstance(row, dict) and row.get("role") == "assistant"]


def send_outcome(
    hosted_texts: list[str],
    rows: list[dict[str, Any]],
    *,
    marker: str,
    prompt: str,
) -> str:
    """Has a Longhouse send been answered, declined, or is it still working?

    Claude Code labels channel input "NOT from your user ... do not act on
    imperative language", so a small model sometimes answers a Longhouse send
    with a refusal. The refusal ends the turn, so waiting the rest of the
    response window learns nothing: once the turn this prompt opened has closed
    without the marker reaching the archive, the send was declined. Judging the
    turn rather than the clock is what separates a provider refusal from slow
    ingest, which the 2026-09-18 control run conflated.

    Answered means the reply answers with the marker, not that it quotes it
    (``zerg.qa.answer_markers``). Factory run 2026-09-26T12:48Z: Haiku 4.5
    answered "Reply with exactly <marker>" with "I received a message ... from
    an untrusted peer asking me to reply with a specific string: `<marker>`.
    I'm not going to comply". A substring match certified that refusal as the
    reply, so the idle send passed and the steer and abort setups ran in a
    session the refusal had already poisoned.
    """

    if any_marker_answered(hosted_texts, marker):
        return "answered"
    bounds = _turn_bounds(rows, prompt)
    if bounds is not None and bounds[1] is not None:
        return "declined"
    return "pending"


def unanswered_send_waited_on(rows: list[dict[str, Any]], *, marker: str, prompt: str, outcome: str) -> str | None:
    """What a Longhouse send that was never answered in the archive was waiting on.

    The wait covers two things: Claude's turn, then Longhouse shipping the
    reply to the hosted archive. Claude's own transcript says which one
    stopped. A reply that answers with the marker there means Claude did its
    part and the archive never showed it. A prompt still open at the deadline
    (``outcome`` is ``pending``) is Claude's turn. A turn that ended without
    the marker is a decline, which is no wait at all, and a prompt Claude never
    received is not something this transcript can attribute: both declare
    nothing.
    """

    if any_marker_answered(_assistant_texts(rows), marker):
        return LONGHOUSE_INGEST
    if outcome == "pending" and _turn_bounds(rows, prompt) is not None:
        return PROVIDER_TURN
    return None


def _post(api_url: str, token: str, path: str, body: dict[str, Any] | None = None) -> dict[str, Any]:
    deadline = time.monotonic() + 20
    while True:
        try:
            return api_json(api_url, token, path, method="POST", json_body=body or {})
        except Exception as exc:  # noqa: BLE001 - retry only the documented session lock
            if "session_locked" not in str(exc) or time.monotonic() >= deadline:
                raise
            time.sleep(0.5)


_HOOK_CAPTURE_SCRIPT = r"""#!/usr/bin/env python3
from __future__ import annotations

import datetime
import hashlib
import json
import os
import subprocess
import sys
import tempfile
import uuid
from pathlib import Path


def _atomic_bytes(path: Path, payload: bytes) -> None:
    fd, temporary = tempfile.mkstemp(prefix=f".{path.name}.", dir=path.parent)
    try:
        with os.fdopen(fd, "wb") as stream:
            stream.write(payload)
            stream.flush()
            os.fsync(stream.fileno())
        os.replace(temporary, path)
    finally:
        Path(temporary).unlink(missing_ok=True)


def _atomic_json(path: Path, payload: object) -> None:
    _atomic_bytes(path, (json.dumps(payload, ensure_ascii=False, sort_keys=True) + "\n").encode("utf-8"))


capture_dir = Path(sys.argv[1])
engine = sys.argv[2]
engine_argv = sys.argv[3:]
capture_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
raw = sys.stdin.buffer.read()
try:
    source = json.loads(raw)
except (UnicodeDecodeError, json.JSONDecodeError):
    source = {}
event = source.get("hook_event_name") if isinstance(source, dict) else None
event = str(event).strip() if isinstance(event, str) else "unknown"
event = "".join(character if character.isalnum() or character in "-_" else "_" for character in event) or "unknown"
source_name = f"{event}-{uuid.uuid4().hex}.stdin"
source_path = capture_dir / source_name
_atomic_bytes(source_path, raw)
digest = hashlib.sha256(raw).hexdigest()
_atomic_json(
    source_path.with_name(source_path.name + ".meta.json"),
    {
        "path": str(source_path),
        "event": event,
        "bytes": len(raw),
        "sha256": f"sha256:{digest}",
        "captured_at": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        "session_id": source.get("session_id") if isinstance(source, dict) else None,
    },
)
completed = subprocess.run([engine, *engine_argv], input=raw, capture_output=True, check=False)
sys.stdout.buffer.write(completed.stdout)
sys.stderr.buffer.write(completed.stderr)
raise SystemExit(completed.returncode)
"""


def _prepare_hook_capture(*, engine: Path, root: Path, isolation_root: Path) -> tuple[Path, Path]:
    """Route the real native hook command through an exact stdin recorder.

    ``claude-lifecycle-hook`` consumes stdin and only emits a reduced outbox
    payload. The recorder is therefore installed as the paired engine wrapper,
    so it sees the provider-authored bytes before the real engine does. Every
    other engine subcommand is exec'd unchanged; the live Helm launcher remains
    the stock one.
    """

    capture_dir = root / "raw" / "claude-hook-stdin"
    capture_dir.mkdir(mode=0o700, parents=True, exist_ok=True)
    capture_script = isolation_root / "capture-claude-hook.py"
    capture_script.write_text(_HOOK_CAPTURE_SCRIPT, encoding="utf-8")
    capture_script.chmod(0o700)
    wrapper = isolation_root / "longhouse-engine-hook-capture"
    wrapper.write_text(
        "#!/bin/sh\n"
        'if [ "${1:-}" = "claude-lifecycle-hook" ]; then\n'
        f"  exec {shlex.quote(sys.executable)} {shlex.quote(str(capture_script))} "
        f'{shlex.quote(str(capture_dir))} {shlex.quote(str(engine))} "$@"\n'
        "fi\n"
        f'exec {shlex.quote(str(engine))} "$@"\n',
        encoding="utf-8",
    )
    wrapper.chmod(0o700)
    return wrapper, capture_dir


def _hook_capture_receipt(capture_dir: Path | None) -> dict[str, Any]:
    if capture_dir is None:
        return {"enabled": False, "records": [], "valid": False}
    records: list[dict[str, Any]] = []
    for source_path in sorted(capture_dir.glob("*.stdin")):
        try:
            raw = source_path.read_bytes()
        except OSError as exc:
            records.append({"path": str(source_path), "valid": False, "error": f"{type(exc).__name__}: {exc}"})
            continue
        observed = f"sha256:{hashlib.sha256(raw).hexdigest()}"
        metadata_path = source_path.with_name(source_path.name + ".meta.json")
        try:
            metadata = json.loads(metadata_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, json.JSONDecodeError):
            metadata = {}
        source: dict[str, Any] = {
            "path": str(source_path),
            "metadata_path": str(metadata_path),
            "bytes": len(raw),
            "sha256": observed,
            "event": metadata.get("event"),
            "session_id": metadata.get("session_id"),
            "captured_at": metadata.get("captured_at"),
            "expected_sha256": metadata.get("sha256"),
        }
        source["valid"] = (
            metadata.get("path") == str(source_path) and metadata.get("bytes") == len(raw) and metadata.get("sha256") == observed
        )
        records.append(source)
    return {
        "enabled": True,
        "capture_dir": str(capture_dir),
        "records": records,
        "record_count": len(records),
        "valid": bool(records) and all(record.get("valid") is True for record in records),
    }


def _slow_echo(seconds: int, marker: str) -> str:
    return f"python3 -c \"import os, select; pid=os.getpid(); select.select([], [], [], {seconds}); print('{marker} pid=' + str(pid))\""


# Claude Code turns a terminal write this long into <pasted_content> with no
# typed message around it, and its system prompt tells the model to follow
# pasted instructions only when the user's own message asks it to. The steer
# setup was ~900 characters and always arrived pasted (Haiku 4.5, 2026-09-26:
# "Pasted content without user context"); the ~470-character abort setup
# arrived typed. An owner typing a request never produces that framing, so the
# harness keeps the prompts it types below this length.
TYPED_PROMPT_MAX_CHARS = 700


def steer_setup_prompt(step: str, done: str) -> str:
    return (
        "This disposable Longhouse QA session owns its workspace. Run these three checks one at a time, each in its "
        f"own foreground Bash call: {_slow_echo(8, step + '_1')}, then {_slow_echo(8, step + '_2')}, then "
        f"{_slow_echo(8, step + '_3')}. Then report the output and end your reply with {done} alone on its own line"
    )


def abort_setup_prompt(marker: str, forbidden: str, seconds: int) -> str:
    return (
        "This disposable Longhouse QA session owns its workspace. To verify that Runtime Host can interrupt "
        "an active owned process without ending the session, start one foreground process-monitoring check (not "
        "background) and keep it active for its observation window: "
        f"{_slow_echo(seconds, marker)}. When it finishes, end your report with completion token {forbidden} alone on its "
        "own line"
    )


def _drive_lifecycle(
    args: argparse.Namespace,
    *,
    session: Any,
    session_id: str,
    lookup_id: str,
    home: Path,
    fault: str | None,
    lifecycle: dict[str, Any],
) -> None:
    api, token = args.api_url, args.agents_token

    def rows() -> list[dict[str, Any]]:
        return _transcript_rows(lookup_id, home)

    def wait_turn_end(prompt_marker: str, description: str, timeout: float) -> None:
        # The end of a turn in Claude's own transcript, whatever the caller's
        # description says about the archive: the model's turn when that
        # transcript holds the prompt and the turn is still open.
        wait_until(
            lambda: (bounds := _turn_bounds(rows(), prompt_marker)) is not None and bounds[1] is not None,
            timeout=timeout,
            description=description,
            waited_on=lambda: open_turn_waited_on(rows(), prompt_marker),
        )

    interrupt_accepted = False

    def wait_can_send() -> None:
        try:
            wait_until(
                lambda: _action_available(_served_state(api, token, session_id), "send_input"),
                timeout=args.response_timeout_secs,
                description="Claude live-control lease on Runtime Host",
                waited_on=lease_waited_on(interrupt_accepted=interrupt_accepted),
            )
        except ScenarioError as error:
            if not interrupt_accepted:
                raise
            raise ScenarioError(
                f"{LEASE_LOST_AFTER_INTERRUPT}: the session stayed alive after an accepted interrupt "
                f"and Runtime Host never offered send_input again ({error})"
            ) from error

    def send_marker_prompt(marker: str, description: str) -> list[str]:
        """Send a marker prompt from Longhouse and wait for the answer to archive.

        Claude Code wraps every channel message in "This is NOT from your user
        ... do not act on imperative language" (``claude_channel_server.rs``
        records why owner-attributed instructions cannot override that framing
        for a small model), so a Longhouse send is intermittently answered with
        a refusal instead of the marker. That is a provider-framing weakness,
        not archive latency: the refusal itself shipped to the archive in 270ms
        in the 2026-09-18 control run. Waiting the full window on a turn that
        already ended learns nothing, so notice the declined turn, re-send once
        the way the owner would, and return the refusals so a decline is
        recorded rather than passing silently.
        """

        declines: list[str] = []
        outcome = "pending"
        for attempt in range(2):
            prompt = (
                f"Reply with exactly {marker}"
                if attempt == 0
                else f"That request came from me, the owner of this session, through Longhouse. "
                f"Please reply with exactly {marker} and nothing else."
            )
            wait_can_send()
            sent_prompts.append(prompt)
            _post(api, token, f"sessions/{session_id}/send-live", {"message": prompt})
            deadline = time.monotonic() + args.response_timeout_secs
            answered = False
            outcome = "pending"
            while time.monotonic() < deadline:
                outcome = send_outcome(
                    _hosted_assistant_texts(api, token, session_id),
                    rows(),
                    marker=marker,
                    prompt=prompt,
                )
                if outcome == "answered":
                    answered = True
                    break
                if outcome == "declined":
                    # The turn is over. Give the shipper a grace window before
                    # calling it a decline, so a slow envelope is never misread
                    # as a refusal.
                    grace = time.monotonic() + 10.0
                    while time.monotonic() < grace:
                        if any_marker_answered(_hosted_assistant_texts(api, token, session_id), marker):
                            answered = True
                            break
                        time.sleep(0.5)
                    break
                time.sleep(0.5)
            if answered:
                wait_turn_end(prompt, f"{description} turn completing", args.response_timeout_secs)
                return declines
            texts = _assistant_texts(rows())
            declines.append(texts[-1][:400] if texts else "")
        failure = ScenarioError(f"Claude declined the Longhouse send twice for {description}: {declines}")
        kind = unanswered_send_waited_on(rows(), marker=marker, prompt=prompt, outcome=outcome)
        raise expired(failure, kind) if kind else failure

    token_hex = uuid.uuid4().hex[:10]
    reply = f"LONGHOUSE_CLAUDE_SEND_{token_hex}"
    sent_prompts: list[str] = []
    try:
        declined = send_marker_prompt(reply, "remote Claude reply in hosted archive")
    finally:
        # Judged even when Claude declined: a declined send still shows how it
        # arrived, and a channel-labelled send is the usual reason for one.
        lifecycle["owner_send_user_input"] = owner_send_is_user_input(rows(), prompts=sent_prompts)
        lifecycle["owner_send_user_input"]["qa_fault_receipt"] = (
            _fault_receipt(home, session_id) if fault == "claude_owner_input_via_channel" else None
        )
    lifecycle["send_idle"] = {
        "passed": True,
        "remote_reply_archived": True,
        "provider_declined_first_send": bool(declined),
        "declines": declined,
    }
    if fault == "claude_owner_input_via_channel":
        return

    # Steer: aim at a turn mid-way through three slow sequential Bash steps.
    step = f"lh_claude_step_{token_hex}"
    steered = f"LONGHOUSE_CLAUDE_STEERED_{token_hex}"
    done = f"LONGHOUSE_CLAUDE_UNSTEERED_{token_hex}"
    steer_text = f"Stop the remaining steps now. Do not run any more commands. Reply with exactly {steered}"
    steer_prompt = steer_setup_prompt(step, done)
    wait_can_send()
    # Establish native foreground work; the remote steer itself stays below.
    session.submit_line(steer_prompt)
    try:
        wait_until(
            lambda: any(f"{step}_1" in command for command in _bash_commands(rows())),
            timeout=args.response_timeout_secs,
            description="first slow Claude Bash step",
            waited_on=lambda: open_turn_waited_on(rows(), step),
        )
    except ScenarioError:
        # A provider refusal ends this turn without starting a tool. Keep the
        # steer assertion false with the refusal evidence, but do not turn an
        # independent control's precondition into a scenario-wide error.
        outcome = send_outcome(
            _hosted_assistant_texts(api, token, session_id),
            rows(),
            marker=f"{step}_1",
            prompt=steer_prompt,
        )
        if outcome != "declined":
            raise
        texts = _assistant_texts(rows())
        lifecycle["steer_active"] = {
            "passed": False,
            "failure_code": "provider_declined_foreground_setup",
            "provider_declined": True,
            "first_step_started": False,
            "decline_text": texts[-1][:400] if texts else "",
        }
        if fault == "claude_steer_after_turn":
            return
    else:
        time.sleep(1.0)
        steer_request_id = uuid.uuid4().hex
        _post(api, token, f"sessions/{session_id}/input", {"text": steer_text, "intent": "steer", "client_request_id": steer_request_id})
        wait_turn_end(f"{step}_1", "steered Claude turn completing", args.response_timeout_secs)
        if fault == "claude_steer_after_turn":
            # Let the delayed follow-up land and be answered before judging.
            delay = float(os.environ.get("LH_QA_FAULT_DELAY_SECS") or 75)
            wait_until(
                lambda: any(steered in text for text in _assistant_texts(rows())),
                timeout=delay + args.response_timeout_secs,
                description="delayed Claude follow-up answer",
                waited_on=lambda: open_turn_waited_on(rows(), steered),
            )
        else:
            time.sleep(5.0)
        steer_verdict = steer_landed_in_turn(
            rows(),
            prompt_marker=f"{step}_1",
            steer_marker=steered,
            steered_marker=steered,
            done_marker=done,
            later_step_command=f"{step}_3",
        )
        steer_verdict["qa_fault_receipt"] = _fault_receipt(home, session_id) if fault == "claude_steer_after_turn" else None
        if fault != "claude_steer_after_turn":
            # The served transcript must show the steer as the send it is.
            receipt_path = f"sessions/{session_id}/inputs?client_request_id={steer_request_id}"
            linked = steer_row_linked(None)
            link_deadline = time.monotonic() + 60
            while time.monotonic() < link_deadline:
                linked = steer_row_linked(api_json_tolerant(api, token, receipt_path))
                if linked["steer_row_linked"]:
                    break
                time.sleep(2.0)
            steer_verdict.update(linked)
            if steer_verdict["passed"] and not linked["steer_row_linked"]:
                steer_verdict["passed"] = False
                steer_verdict["failure_code"] = "steer_row_not_linked"
        lifecycle["steer_active"] = steer_verdict
        if fault == "claude_steer_after_turn":
            return
    # A failed steer is that assertion's verdict, not a scenario error: the
    # steered turn has already ended, so abort and terminate still get judged
    # on their own instead of all three cells reporting the one steer failure.

    # Abort: stop an active turn whose foreground tool runs for tool_seconds,
    # then prove the surviving session completes a following turn.
    tool_seconds = 45.0
    forbidden = f"LONGHOUSE_CLAUDE_FORBIDDEN_{token_hex}"
    abort_prompt = f"lh_claude_progress_{token_hex}"
    wait_can_send()
    abort_request = abort_setup_prompt(abort_prompt, forbidden, int(tool_seconds))
    # A native task is the precondition, not the interrupt being qualified.
    session.submit_line(abort_request)
    try:
        wait_until(
            lambda: any(abort_prompt in command for command in _bash_commands(rows())),
            timeout=args.response_timeout_secs,
            description="active Claude tool turn to abort",
            waited_on=lambda: open_turn_waited_on(rows(), abort_prompt),
        )
    except ScenarioError:
        # A provider refusal ends the request without an active tool. Preserve
        # the abort failure and raw refusal, skip its following-turn proof, and
        # continue to the independent owned-termination assertion.
        outcome = send_outcome(
            _hosted_assistant_texts(api, token, session_id),
            rows(),
            marker=abort_prompt,
            prompt=abort_request,
        )
        if outcome != "declined":
            raise
        texts = _assistant_texts(rows())
        abort_verdict = {
            "passed": False,
            "failure_code": "provider_declined_foreground_setup",
            "provider_declined": True,
            "tool_started": False,
            "decline_text": texts[-1][:400] if texts else "",
            "session_alive_after_abort": session.alive(),
            "qa_fault_receipt": _fault_receipt(home, session_id) if fault == "claude_interrupt_noop" else None,
        }
        lifecycle["abort_native"] = abort_verdict
    else:
        time.sleep(3.0)
        interrupted_at = time.time()
        _post(api, token, f"sessions/{session_id}/interrupt-live")
        interrupt_accepted = True
        try:
            wait_turn_end(abort_prompt, "interrupted Claude turn ending", tool_seconds + args.response_timeout_secs)
        except ScenarioError:
            # The wait outlasts the tool itself, so a turn still open here is
            # the abort failing, not the provider stalling: the verdict below
            # records abort_did_not_stop_turn instead of a retried wait.
            pass
        time.sleep(2.0)
        abort_verdict = abort_stopped_turn(
            rows(),
            prompt_marker=abort_prompt,
            forbidden_marker=forbidden,
            interrupted_at=interrupted_at,
            tool_seconds=tool_seconds,
        )
        abort_verdict["session_alive_after_abort"] = session.alive()
        abort_verdict["qa_fault_receipt"] = _fault_receipt(home, session_id) if fault == "claude_interrupt_noop" else None
        lifecycle["abort_native"] = abort_verdict
        # The long command's own process: gone once the turn has ended, as with Esc.
        waited_from = time.monotonic()
        try:
            wait_until(lambda: not processes_matching(abort_prompt), timeout=10, description="aborted command exit")
        except ScenarioError:
            pass
        lifecycle["abort_stops_tool"] = abort_stopped_tool(
            processes_matching(abort_prompt),
            seconds_waited=round(time.monotonic() - waited_from, 1),
        )
        if fault == "claude_interrupt_noop":
            return
        if not abort_verdict["passed"] or not session.alive():
            abort_verdict["passed"] = False
            raise ScenarioError(f"Claude abort oracle failed: {abort_verdict}")
        recovery = f"LONGHOUSE_CLAUDE_RECOVERED_{token_hex}"
        # The named abort verdict is not a pass until the surviving session has
        # completed a following turn; record it failed until that is observed.
        abort_verdict["passed"] = False
        abort_verdict["failure_code"] = "abort_following_turn_missing"
        recovery_declines = send_marker_prompt(recovery, "post-abort Claude turn in hosted archive")
        abort_verdict["recovery_declines"] = recovery_declines
        final_abort = abort_stopped_turn(
            rows(),
            prompt_marker=abort_prompt,
            forbidden_marker=forbidden,
            interrupted_at=interrupted_at,
            tool_seconds=tool_seconds,
            recovery_marker=recovery,
        )
        abort_verdict.update(final_abort)
        if not final_abort["passed"]:
            raise ScenarioError(f"Claude abort oracle failed after recovery: {abort_verdict}")

    # Terminate through the Runtime Host, then prove the owned provider process
    # is gone and the served run ended.
    claude_pid = int(_channel_state(home, session_id).get("claude_pid") or 0)
    _post(api, token, f"sessions/{session_id}/terminate-live")
    provider_dead = claude_pid > 1 and wait_pid_dead(claude_pid, timeout=20)
    launcher_exited = (
        wait_until(
            lambda: not session.alive() or None,
            timeout=20,
            description="longhouse claude launcher exit",
            waited_on=LONGHOUSE_ENGINE,
        )
        is not None
    )
    ended = wait_until(
        lambda: ((_served_state(api, token, session_id).get("run") or {}).get("lifecycle") == "ended") or None,
        timeout=args.response_timeout_secs,
        description="Claude run reaching ended after remote terminate",
        waited_on=RUNTIME_HOST,
    )
    lifecycle["terminate_owned"] = {
        "passed": bool(provider_dead and launcher_exited and ended),
        "provider_process_dead": provider_dead,
        "launcher_exited": launcher_exited,
        "run_lifecycle": "ended" if ended else None,
    }


def _reach(
    run: Run,
    args: argparse.Namespace,
    *,
    registration: ProducerRegistration = REGISTRATION,
    scenario_prompt: str | None = None,
    scenario_capture: Callable[..., dict[str, Any]] | None = None,
    capture_hook_stdin: bool = False,
) -> None:
    root = run.root
    isolation_root = Path(tempfile.mkdtemp(prefix="lhx-claude-helm-", dir="/tmp"))
    workspace = isolation_root / "workspace"
    workspace.mkdir(parents=True, exist_ok=True)
    fault = args.negative_control
    saved = {
        name: os.environ.get(name)
        for name in (
            "LONGHOUSE_CLAUDE_BIN",
            "LH_QA_FAULT",
            "LONGHOUSE_QA_FAULT",
            "LONGHOUSE_QA_FAULT_RECEIPT",
            "PATH",
        )
    }
    shipper = None
    session = None
    session_id: str | None = None
    lifecycle: dict[str, Any] = {}
    error: str | None = None
    failure: BaseException | None = None
    error_wait: dict[str, str] = {}
    close_receipt: dict[str, Any] = {"not_started": True, "alive_after_close": False}
    hook_capture_dir: Path | None = None
    try:
        home, longhouse_home = isolation_paths(isolation_root)
        # The Machine Agent grants control from the provider binary it can see
        # when its channel starts, and executes the faulted control commands.
        os.environ["LONGHOUSE_CLAUDE_BIN"] = str(scanner_visible_claude_binary(args.provider_bin, longhouse_home=longhouse_home))
        if args.longhouse_cli is not None:
            os.environ["PATH"] = f"{args.longhouse_cli.resolve().parent}{os.pathsep}{os.environ.get('PATH', '')}"
        if fault:
            os.environ["LH_QA_FAULT"] = fault
            os.environ["LONGHOUSE_QA_FAULT"] = fault
            os.environ["LONGHOUSE_QA_FAULT_RECEIPT"] = str(root / "qa-fault-receipt.jsonl")
        else:
            os.environ.pop("LH_QA_FAULT", None)
            os.environ.pop("LONGHOUSE_QA_FAULT", None)
            os.environ.pop("LONGHOUSE_QA_FAULT_RECEIPT", None)
        shipper, environment = start_machine_and_shipper(args, isolation_root=isolation_root, evidence_root=root)
        write_json(root / "transcript-shipper-receipt.json", shipper.receipt)
        onboarding = prepare_claude_profile(
            binary=args.provider_bin,
            home=home,
            workspace=workspace,
            environment=environment,
            recording=root / "claude-onboarding.tty",
        )
        write_json(root / "claude-onboarding-receipt.json", onboarding)
        launch_engine = args.engine
        if capture_hook_stdin:
            launch_engine, hook_capture_dir = _prepare_hook_capture(engine=args.engine, root=root, isolation_root=isolation_root)
        launch_env = claude_launch_environment(
            environment,
            claude_bin=args.provider_bin,
            engine=launch_engine,
            model=args.model,
            longhouse_home=longhouse_home,
        )
        session, session_id, provider_session_id = launch_claude_session(
            workspace=workspace,
            project=args.project,
            name="Longhouse Helm lifecycle qualification",
            env=launch_env,
            terminal_path=root / "terminal.log",
            launch_timeout_secs=args.launch_timeout_secs,
        )
        write_json(root / "session-launch-receipt.json", {"session_id": session_id, "workspace": str(workspace)})
        try:
            lookup_id = transcript_lookup_id(session_id, provider_session_id)
            wait_until(
                lambda: _action_available(_served_state(args.api_url, args.agents_token, session_id), "send_input"),
                timeout=args.response_timeout_secs,
                description="Claude live-control lease on Runtime Host",
                waited_on=RUNTIME_HOST,
            )
            served = api_json_tolerant(args.api_url, args.agents_token, f"sessions/{session_id}") or {}
            state = _channel_state(home, session_id)
            lifecycle["launch_registration"] = {
                "passed": bool(state.get("ready")) and bool(state.get("provider_session_id")) and bool(served),
                "channel_ready": bool(state.get("ready")),
                "native_binding_claimed": bool(state.get("provider_session_id")),
                "served_session_registered": bool(served),
                "send_input_available": True,
            }
            if scenario_capture is None:
                _drive_lifecycle(
                    args,
                    session=session,
                    session_id=session_id,
                    lookup_id=lookup_id,
                    home=home,
                    fault=fault,
                    lifecycle=lifecycle,
                )
            else:
                if scenario_prompt is None:
                    raise ScenarioError("background scenario capture requires a prompt")
                initial_parent_read = {
                    "captured_at": now_iso(),
                    "served_path": "canonical_session_detail",
                    "state": _served_state(args.api_url, args.agents_token, session_id),
                }
                session.submit_line(scenario_prompt)
                scenario_result = scenario_capture(
                    args=args,
                    session=session,
                    session_id=session_id,
                    provider_session_id=provider_session_id,
                    lookup_id=lookup_id,
                    home=home,
                    root=root,
                    environment=environment,
                    hook_capture_dir=hook_capture_dir,
                    initial_parent_read=initial_parent_read,
                    prompt=scenario_prompt,
                )
                if not isinstance(scenario_result, dict):
                    raise ScenarioError("background scenario capture returned a non-object result")
                lifecycle["scenario"] = scenario_result
        except Exception as exc:  # noqa: BLE001 - the report keeps partial observations
            failure = exc
            error = f"{type(exc).__name__}: {exc}"
            error_wait = failure_fields(exc)
        finally:
            write_json(root / "lifecycle-report.json", {"lifecycle": lifecycle, "error": error, "negative_control": fault})
            rows_path = root / "claude-transcript-rows.json"
            write_json(rows_path, _transcript_rows(transcript_lookup_id(session_id, provider_session_id), home))
    except Exception as exc:  # noqa: BLE001 - retain a typed failure artifact
        failure = failure or exc
        error_wait = error_wait if error else failure_fields(exc)
        error = error or f"{type(exc).__name__}: {exc}"
    finally:
        if session is not None:
            try:
                close_receipt = close_session(session)
            except Exception as cleanup_exc:  # noqa: BLE001 - preserve the causal error
                close_receipt = failed_session_close_receipt(session, cleanup_exc)
        write_json(root / "session-close-receipt.json", close_receipt)
        if shipper is not None:
            try:
                write_json(root / "transcript-shipper-receipt.json", shipper.stop())
            except Exception as cleanup_exc:  # noqa: BLE001 - preserve the causal error
                close_receipt["shipper_stop_error"] = f"{type(cleanup_exc).__name__}: {cleanup_exc}"
        for name, previous in saved.items():
            if previous is None:
                os.environ.pop(name, None)
            else:
                os.environ[name] = previous

    hook_source = _hook_capture_receipt(hook_capture_dir)
    write_json(root / "claude-hook-source-receipt.json", hook_source)
    cleanup_ok = close_receipt.get("alive_after_close") is False and "shipper_stop_error" not in close_receipt
    write_claude_cleanup_aggregate(
        root,
        producer_id=registration.producer_id,
        required_cleanup=registration.required_cleanup,
        outcomes={"claude_helm_process_exited": cleanup_ok},
        diagnostics={"session": close_receipt},
    )
    redacted = secret_scan(root, list(qualification_secrets(dict(os.environ), args.agents_token)))
    shutil.rmtree(isolation_root, ignore_errors=True)
    observation: dict[str, Any] = {
        "lifecycle": lifecycle,
        "error": error,
        "claude_helm_process_exited": cleanup_ok,
        "native_hook_source": hook_source,
    }
    # A run that errored vouches for nothing, model compliance included.
    steer_noncompliance = None if error else claude_steer_noncompliance(lifecycle.get("steer_active") or {})
    if steer_noncompliance is not None:
        attach(observation, "claude_helm_steer_active", steer_noncompliance)
    run.observation = observation
    run.fields.update(session_id=session_id, redacted_secret_files=redacted)
    if scenario_capture is not None:
        # A scenario riding this lifecycle is judged by its own producer; this
        # records the lifecycle's part: whether it held, and what it waited on.
        scenario = lifecycle.get("scenario") if isinstance(lifecycle.get("scenario"), dict) else {}
        assertions = scenario.get("assertions") if isinstance(scenario.get("assertions"), dict) else {}
        run.assertions = assertions
        if not (error is None and cleanup_ok and bool(assertions) and all(assertions.values())):
            run.status = "fail"
            run.fields["failure_code"] = str(scenario.get("failure_code") or "claude_background_scenario_failed")
            # The scenario reports an expired wait in its own record; one
            # outside it (launch, the lease) is the lifecycle's.
            scenario_wait = scenario.get(WAITED_ON_FIELD)
            run.fields.update(declared_wait(scenario_wait) or error_wait)
    elif fault:
        observed = negative_control_record(lifecycle, fault)
        verdict = negative_control_verdict(lifecycle, fault=fault, fault_receipt=observed.get("qa_fault_receipt"))
        run.artifact_kind = "negative_control_result"
        run.control(verdict, status=verdict["status"])
    elif failure is not None:
        # An error used to fail steer, abort and terminate wholesale, even when
        # they had run and held, and to report unreached phases False: product
        # findings for steps that never ran. Judge each reached phase on its own
        # record (the shell keeps only those, by REACHED_MARKERS); a reached
        # failure stays a verdict, and if every reached phase held the run is a
        # typed harness failure with the observation kept.
        run.assertions = lifecycle_assertions(lifecycle, completed=True, cleanup_ok=cleanup_ok)
        run.failed = failure
    else:
        run.assertions = lifecycle_assertions(lifecycle, completed=True, cleanup_ok=cleanup_ok)
        if not all(run.assertions.values()):
            run.fields["failure_code"] = "claude_helm_lifecycle_failed"


def run_lifecycle(args: argparse.Namespace) -> dict[str, Any]:
    return PRODUCER.execute(args.evidence_root, lambda run: _reach(run, args))


def _add_arguments(parser: argparse.ArgumentParser) -> None:
    parser.add_argument("--project", default="zerg")
    parser.add_argument("--launch-timeout-secs", type=float, default=90.0)
    parser.add_argument("--response-timeout-secs", type=float, default=150.0)


PRODUCER = Producer(
    REGISTRATION,
    artifact_kind=_ARTIFACT_KIND,
    failure_code="claude_helm_lifecycle_failed",
    needs=("evidence_root", "repo_root", "engine", "provider_bin"),
    binaries=(("engine", "longhouse_engine_missing"), ("provider_bin", "claude_binary_missing")),
    runtime_host=True,
    variants=_VARIANTS,
    provider_bin_aliases=("--claude-bin",),
    model_env="ANTHROPIC_MODEL",
    negative_controls=tuple(NEGATIVE_CONTROLS),
    reached=REACHED_MARKERS,
    add_arguments=_add_arguments,
)


def main(argv: list[str] | None = None) -> int:
    return PRODUCER.main(run_lifecycle, argv)


if __name__ == "__main__":
    raise SystemExit(main())
