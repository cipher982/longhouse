"""The engine command id a send or steer goes out under, and what its reply means.

A send's one record is its input receipt. The Machine Agent answers each
command with a ``command_result`` naming the command id; when that answer
arrives after the dispatcher stopped waiting, the server finds the receipt
from the id alone. Every id here is derived from fields the receipt already
holds, so the dispatch side and the lookup side call the same functions and
the send path writes nothing extra.

- Helm send and steer: ``managed_control_command_id(session, type,
  delivery_request_id)``.
- Queue drain: the seed is :func:`drain_attempt_request_id` (the receipt id,
  then one id per requeue); the receipt's ``delivery_request_id`` is the
  drain's claim token.
- Console steer: :func:`console_steer_command_id` (run id and the client's
  request id).

Dependency-free on purpose: catalogd's store imports it.
"""

from __future__ import annotations

import hashlib
import json
from dataclasses import dataclass
from typing import Any
from typing import Mapping

MANAGED_CONTROL_COMMAND_PREFIX = "managed-control:"
MANAGED_CONTROL_COMMAND_ID_MAX_CHARS = 96
SEND_TEXT_COMMAND = "session.send_text"
STEER_TEXT_COMMAND = "session.steer_text"
RECEIPT_RECORDED_COMMANDS = frozenset({SEND_TEXT_COMMAND, STEER_TEXT_COMMAND})
_CONSOLE_STEER_SEPARATOR = ":steer:"

# Error codes meaning the Machine Agent does not know whether the provider took
# the input. They never settle a receipt.
INDETERMINATE_REPLY_CODES = frozenset({"command_indeterminate", "delivery_unknown", "steer_outcome_unknown"})
# Refusals before the model saw the text: the on-time path returns the input to
# the queue for them (managed_control_dispatcher), so a late one does too.
REFUSED_BEFORE_DELIVERY_CODES = frozenset({"session_not_attached", "turn_active", "input_not_claimed"})


def managed_control_command_id(session_id: str, command_type: str, seed: str) -> str:
    """The engine command id for one managed-control command."""

    command_id = f"{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{seed}"
    if len(command_id) <= MANAGED_CONTROL_COMMAND_ID_MAX_CHARS:
        return command_id
    digest = hashlib.sha256(seed.encode()).hexdigest()[:20]
    return f"{MANAGED_CONTROL_COMMAND_PREFIX}{session_id}:{command_type}:{digest}"


def parse_managed_control_command_id(command_id: str) -> tuple[str, str] | None:
    """(session_id, command_type) of a managed-control command id."""

    if not command_id.startswith(MANAGED_CONTROL_COMMAND_PREFIX):
        return None
    parts = command_id[len(MANAGED_CONTROL_COMMAND_PREFIX) :].split(":", 2)
    if len(parts) != 3 or not all(parts):
        return None
    return parts[0], parts[1]


def drain_attempt_request_id(receipt_id: str, error_json: object) -> str:
    """The receipt id on its first drain attempt, then one id per requeue."""

    error = error_json
    if isinstance(error, str) and error:
        try:
            error = json.loads(error)
        except ValueError:
            error = None
    attempts = error.get("attempts") if isinstance(error, dict) and error.get("reason") == "transient" else None
    if isinstance(attempts, int) and attempts > 0:
        return f"{receipt_id}:retry-{attempts}"
    return receipt_id


def receipt_command_seeds(
    *,
    receipt_id: str,
    delivery_request_id: str | None,
    error_json: object,
    delivery_attempts: int | None,
) -> set[str]:
    """Every seed a dispatch of this receipt can have gone out under.

    The drain reads its seed from ``error_json`` when it claims the receipt;
    the stale sweeper rewrites that field later, so the attempt count also
    comes from ``delivery_attempts``, which requeue sets alongside it.
    """

    seeds = {receipt_id, drain_attempt_request_id(receipt_id, error_json)}
    if delivery_attempts:
        seeds.add(f"{receipt_id}:retry-{int(delivery_attempts)}")
    if delivery_request_id:
        seeds.add(delivery_request_id)
    return seeds


def console_steer_command_id(run_id: str, client_request_id: str) -> str:
    return f"{run_id}{_CONSOLE_STEER_SEPARATOR}{client_request_id}"


def parse_console_steer_command_id(command_id: str) -> str | None:
    """The client_request_id of a Console steer command id."""

    if command_id.startswith(MANAGED_CONTROL_COMMAND_PREFIX):
        return None
    run_id, separator, client_request_id = command_id.partition(_CONSOLE_STEER_SEPARATOR)
    if not separator or not run_id or not client_request_id:
        return None
    return client_request_id


@dataclass(frozen=True)
class SendReplyOutcome:
    """What a send's command_result says happened to the input."""

    delivered: bool
    error: str | None = None
    transcript_event_id: str | None = None
    # Nothing reached the model: the input goes back to the queue, not to failed.
    requeue: bool = False


def send_reply_outcome(message: Mapping[str, Any], *, managed_control: bool) -> SendReplyOutcome | None:
    """Read a send or steer reply the way the on-time dispatch path does.

    None means the reply proves nothing either way. A managed-control success
    must carry ``exit_code`` (``_engine_command_result_data``); a Console steer
    success has none.
    """

    result = message.get("result")
    result = result if isinstance(result, Mapping) else {}
    if message.get("ok") is True:
        if not managed_control:
            return SendReplyOutcome(delivered=True)
        if "exit_code" not in result:
            return None
        try:
            exit_code = int(result.get("exit_code"))
        except (TypeError, ValueError):
            return None
        if exit_code == 0:
            event_id = result.get("transcript_event_id")
            valid_event = isinstance(event_id, str) and 0 < len(event_id) <= 128
            return SendReplyOutcome(delivered=True, transcript_event_id=event_id if valid_event else None)
        detail = str(result.get("stderr") or result.get("stdout") or "").strip()
        return SendReplyOutcome(delivered=False, error=detail or f"Machine Agent send exited with {exit_code}")
    if message.get("ok") is not False:
        return None
    error = message.get("error")
    error = error if isinstance(error, Mapping) else {}
    code = str(error.get("code") or "").strip()
    if code in INDETERMINATE_REPLY_CODES:
        return None
    text = str(error.get("message") or "").strip() or "Machine Agent control command failed"
    return SendReplyOutcome(
        delivered=False,
        error=f"{code}: {text}" if code else text,
        requeue=code in REFUSED_BEFORE_DELIVERY_CODES,
    )
