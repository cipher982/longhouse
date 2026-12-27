#!/usr/bin/env python3
"""Loopback-only fake model endpoint used by Longhouse provider QA.

The endpoint serves OpenAI Chat Completions/Responses, Anthropic Messages, and
Gemini. Optional ordered JSON scenarios match input markers; without a script,
the Console served-state behavior remains request-derived.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import json
import os
import re
import socket
import threading
import time
from dataclasses import dataclass
from http.server import BaseHTTPRequestHandler
from http.server import ThreadingHTTPServer
from pathlib import Path
from typing import Any
from urllib.parse import unquote
from urllib.parse import urlsplit
from uuid import uuid4

HOST = "127.0.0.1"
INPUT_TOKENS = 32
OUTPUT_TOKENS = 8
TOTAL_TOKENS = INPUT_TOKENS + OUTPUT_TOKENS
PROMPT_MARKER = re.compile(r'concatenate the prefix "([^"]+)" and suffix "([^"]+)"', re.IGNORECASE)
GEMINI_GENERATE = re.compile(r"(?:^|/)models/(.+):(streamGenerateContent|generateContent|countTokens)$")
# `LH_<PROVIDER>_<STEP>_<32 hex>` is the Console lifecycle's marker (provider_console_lifecycle.py).
SCRIPTED_INPUT_MARKER = re.compile(
    r"\b(?:LONGHOUSE_PI_PROBE_[a-f0-9]{32}|(?:OMP|PI)_HELM_[A-Z0-9_]+_[a-f0-9]{16}|LH_(?:[A-Z]+_)+[a-f0-9]{32})\b"
)


@dataclass(frozen=True)
class Pacing:
    """Stream a reply one token per delta at `rate` tokens/second after `initial_delay` seconds.

    `tokens` with no scripted reply generates filler words, with a unique marker word
    at token 0 and every `marker_every` tokens after it, so a reader can time the stream.
    """

    rate: float
    initial_delay: float = 0.0
    tokens: int | None = None
    marker_every: int = 20
    marker_prefix: str = "LHPACE"
    # Reasoning words streamed as `reasoning_content` (chat completions only)
    # inside the initial delay, before the reply starts.
    reasoning_tokens: int = 0
    # Reasoning word prefix. Empty keeps the historic `THINKING000` words; set, the words are `<prefix>0000`, `<prefix>0001`...
    # so a harness can time each reasoning chunk by a word unique to its cell.
    reasoning_prefix: str = ""


@dataclass(frozen=True)
class GenerationPlan:
    text: str | None
    tool_call: tuple[str, dict] | None
    turn_id: str | None = None
    pace: Pacing | None = None
    tool_calls: tuple[tuple[str, dict], ...] = ()
    wait_gate: str | None = None
    gate_timeout_s: float = 30.0
    open_gate: str | None = None
    # A provider-side failure instead of a reply (``PROVIDER_ERRORS``), and the
    # message the provider would get, so a harness can find it downstream.
    error: str | None = None
    error_message: str | None = None
    # The token counts a Chat Completions answer reports instead of the fixed ones (``_openai_usage``): a harness that
    # needs a provider to see a nearly full context window (OpenCode's auto compaction) scripts them per turn.
    usage: dict[str, int] | None = None

    def effective_tool_calls(self) -> tuple[tuple[str, dict], ...]:
        if self.tool_calls:
            return self.tool_calls
        if self.tool_call is not None:
            return (self.tool_call,)
        return ()


_FILLER_WORDS = ("amber", "birch", "cedar", "dune", "ember", "fjord", "grove", "heath", "inlet", "juniper")
_TOKEN_SPLIT = re.compile(r"\s*\S+|\s+$")


def parse_pacing(value: object, *, where: str = "pace") -> Pacing:
    if not isinstance(value, dict):
        raise ValueError(f"{where} must be an object")
    unknown = set(value) - {"rate", "initial_delay", "tokens", "marker_every", "marker_prefix", "reasoning_tokens", "reasoning_prefix"}
    if unknown:
        raise ValueError(f"{where} has unknown keys: {sorted(unknown)}")

    def number(key: str, default: float | None) -> float | None:
        raw = value.get(key, default)
        if raw is None:
            return None
        if isinstance(raw, bool) or not isinstance(raw, (int, float)) or raw < 0:
            raise ValueError(f"{where}.{key} must be a non-negative number")
        return float(raw)

    rate = number("rate", None)
    if not rate:
        raise ValueError(f"{where}.rate must be a positive number")
    tokens = number("tokens", None)
    marker_every = number("marker_every", 20)
    prefix = value.get("marker_prefix", "LHPACE")
    if not isinstance(prefix, str) or not re.fullmatch(r"[A-Za-z0-9]+", prefix):
        raise ValueError(f"{where}.marker_prefix must be alphanumeric")
    if tokens is not None and tokens < 1:
        raise ValueError(f"{where}.tokens must be at least 1")
    if not marker_every or marker_every < 1:
        raise ValueError(f"{where}.marker_every must be at least 1")
    reasoning_prefix = value.get("reasoning_prefix", "")
    if not isinstance(reasoning_prefix, str) or (reasoning_prefix and not re.fullmatch(r"[A-Za-z0-9]+", reasoning_prefix)):
        raise ValueError(f"{where}.reasoning_prefix must be alphanumeric")
    return Pacing(
        rate=rate,
        initial_delay=number("initial_delay", 0.0) or 0.0,
        tokens=int(tokens) if tokens is not None else None,
        marker_every=int(marker_every),
        marker_prefix=prefix,
        reasoning_tokens=int(number("reasoning_tokens", 0) or 0),
        reasoning_prefix=reasoning_prefix,
    )


def pace_marker(pace: Pacing, index: int) -> str:
    return f"{pace.marker_prefix}{index:04d}"


REASONING_WORD = "THINKING"


def reasoning_chunks(pace: Pacing) -> list[tuple[str, float]]:
    """Reasoning deltas, spread over the initial delay so they end before the reply begins."""
    if pace.reasoning_tokens and pace.initial_delay <= 0:
        raise ValueError("pace.reasoning_tokens needs a positive initial_delay")
    count = pace.reasoning_tokens
    word = (lambda i: f"{pace.reasoning_prefix}{i:04d}") if pace.reasoning_prefix else (lambda i: f"{REASONING_WORD}{i:03d}")
    return [(f"{word(i)} ", pace.initial_delay * (i + 1) / (count + 1)) for i in range(count)]


def _reasoning_on(pace: Pacing | None) -> bool:
    return pace is not None and pace.reasoning_tokens > 0


def _thinking_requested(payload: dict) -> bool:
    """Anthropic returns thinking blocks only to a request that enabled thinking; a client that gets one it did not ask for
    (Claude Code does) retries the request, which streams the reply again."""
    thinking = payload.get("thinking")
    return isinstance(thinking, dict) and thinking.get("type") in ("enabled", "adaptive")


def _reasoning_text(pace: Pacing) -> str:
    return "".join(chunk for chunk, _at in reasoning_chunks(pace))


def _responses_reasoning_frames(pace: Pacing) -> tuple[list[tuple], dict]:
    """Responses API: a `reasoning` output item at output_index 0 streamed as summary text deltas."""
    item_id = f"rs_{uuid4().hex}"
    done = {"id": item_id, "type": "reasoning", "summary": [{"type": "summary_text", "text": _reasoning_text(pace)}]}
    ref = {"item_id": item_id, "output_index": 0, "summary_index": 0}
    frames: list[tuple] = [
        (
            "response.output_item.added",
            {"type": "response.output_item.added", "output_index": 0, "item": {"id": item_id, "type": "reasoning", "summary": []}},
        ),
        (
            "response.reasoning_summary_part.added",
            {"type": "response.reasoning_summary_part.added", **ref, "part": {"type": "summary_text", "text": ""}},
        ),
    ]
    frames.extend(
        ("response.reasoning_summary_text.delta", {"type": "response.reasoning_summary_text.delta", **ref, "delta": chunk}, at)
        for chunk, at in reasoning_chunks(pace)
    )
    frames.extend(
        [
            (
                "response.reasoning_summary_text.done",
                {"type": "response.reasoning_summary_text.done", **ref, "text": _reasoning_text(pace)},
            ),
            (
                "response.reasoning_summary_part.done",
                {"type": "response.reasoning_summary_part.done", **ref, "part": {"type": "summary_text", "text": _reasoning_text(pace)}},
            ),
            ("response.output_item.done", {"type": "response.output_item.done", "output_index": 0, "item": done}),
        ]
    )
    return frames, done


def _anthropic_thinking_frames(pace: Pacing) -> list[tuple]:
    """Anthropic Messages: a `thinking` content block at index 0 before the text block."""
    frames: list[tuple] = [
        (
            "content_block_start",
            {"type": "content_block_start", "index": 0, "content_block": {"type": "thinking", "thinking": "", "signature": ""}},
        )
    ]
    frames.extend(
        (
            "content_block_delta",
            {"type": "content_block_delta", "index": 0, "delta": {"type": "thinking_delta", "thinking": chunk}},
            at,
        )
        for chunk, at in reasoning_chunks(pace)
    )
    # A real thinking block ends with its signature; a client that finds none treats the block as malformed and retries.
    frames.append(
        (
            "content_block_delta",
            {"type": "content_block_delta", "index": 0, "delta": {"type": "signature_delta", "signature": "longhouse-mock-signature"}},
        )
    )
    frames.append(("content_block_stop", {"type": "content_block_stop", "index": 0}))
    return frames


def paced_text(pace: Pacing) -> str:
    """The generated reply for a pace with `tokens` and no scripted text."""
    if pace.tokens is None:
        raise ValueError("pace.tokens is required when the turn has no reply text")
    # A marker at token 0, every `marker_every` after it, and on the last token (so the end of the stream is timeable too).
    words = [
        pace_marker(pace, i) if i % pace.marker_every == 0 or i == pace.tokens - 1 else _FILLER_WORDS[i % len(_FILLER_WORDS)]
        for i in range(pace.tokens)
    ]
    return " ".join(words)


def pace_schedule(pace: Pacing, text: str) -> list[tuple[int, str, float]]:
    """(token index, marker word, seconds after the stream opens) for every marker token."""
    out = []
    for index, token in enumerate(_TOKEN_SPLIT.findall(text)):
        word = token.strip()
        if word.startswith(pace.marker_prefix) and word == pace_marker(pace, index):
            out.append((index, word, pace.initial_delay + index / pace.rate))
    return out


def _text_chunks(text: str, pace: Pacing | None = None) -> list[tuple[str, float]]:
    """Split a reply into (delta, seconds after the stream opens) pairs.

    Unpaced: the historic two halves, both sent at once. Paced: one token per delta.
    """
    if pace is None:
        cut = max(1, len(text) // 2)
        halves = [text[:cut], text[cut:]] if text[cut:] else [text]
        return [(half, 0.0) for half in halves]
    tokens = _TOKEN_SPLIT.findall(text) or [text]
    return [(token, pace.initial_delay + index / pace.rate) for index, token in enumerate(tokens)]


# A provider-side failure a turn can answer with instead of a reply, as each wire API's own vendor sends it: the
# status, the error body and any retry header. `network` drops the connection without an answer. A harness puts a
# marker in `error_message` and looks for it where a person would read the failure.
PROVIDER_ERRORS = ("auth", "quota", "rate_limit", "model", "server", "network")


def provider_error_response(flavor: str, error: str, message: str) -> tuple[int, dict, dict[str, str]]:
    """(status, JSON body, headers) for ``error`` on the ``flavor`` wire (openai, anthropic or gemini)."""

    if error not in PROVIDER_ERRORS or error == "network":
        raise ValueError(f"no HTTP answer for provider error {error!r}")
    retry = {"retry-after": "0", "retry-after-ms": "10"} if error in ("rate_limit", "server") else {}
    if flavor == "anthropic":
        status, kind = {
            "auth": (401, "authentication_error"),
            # Anthropic answers an empty credit balance with a 400, not a 429.
            "quota": (400, "invalid_request_error"),
            "rate_limit": (429, "rate_limit_error"),
            "model": (404, "not_found_error"),
            "server": (529, "overloaded_error"),
        }[error]
        if error == "quota":
            message = f"Your credit balance is too low to access the Anthropic API. {message}"
        return status, {"type": "error", "error": {"type": kind, "message": message}}, retry
    if flavor == "gemini":
        status, code, reason = {
            "auth": (400, "INVALID_ARGUMENT", "API_KEY_INVALID"),
            "quota": (429, "RESOURCE_EXHAUSTED", "QUOTA_EXCEEDED"),
            "rate_limit": (429, "RESOURCE_EXHAUSTED", "RATE_LIMIT_EXCEEDED"),
            "model": (404, "NOT_FOUND", "MODEL_NOT_FOUND"),
            "server": (503, "UNAVAILABLE", "SERVICE_UNAVAILABLE"),
        }[error]
        detail = {"@type": "type.googleapis.com/google.rpc.ErrorInfo", "reason": reason, "domain": "googleapis.com"}
        return status, {"error": {"code": status, "message": message, "status": code, "details": [detail]}}, retry
    status, kind, code = {
        "auth": (401, "invalid_request_error", "invalid_api_key"),
        "quota": (429, "insufficient_quota", "insufficient_quota"),
        "rate_limit": (429, "requests", "rate_limit_exceeded"),
        "model": (404, "invalid_request_error", "model_not_found"),
        "server": (500, "server_error", None),
    }[error]
    return status, {"error": {"message": message, "type": kind, "param": None, "code": code}}, retry


def load_script(path: Path) -> tuple[list[dict], str]:
    raw = path.read_bytes()
    try:
        value = json.loads(raw)
    except (json.JSONDecodeError, UnicodeDecodeError) as exc:
        raise ValueError(f"script is not valid JSON: {path}") from exc
    if not isinstance(value, dict) or not isinstance(value.get("turns"), list):
        raise ValueError("script must be an object with an ordered 'turns' array")

    turns = value["turns"]
    seen_ids: set[str] = set()
    for index, turn in enumerate(turns):
        if not isinstance(turn, dict):
            raise ValueError(f"turn {index} must be an object")
        turn_id = turn.get("id")
        marker = turn.get("match")
        if not isinstance(turn_id, str) or not turn_id:
            raise ValueError(f"turn {index} needs a non-empty string id")
        if turn_id in seen_ids:
            raise ValueError(f"duplicate turn id: {turn_id}")
        seen_ids.add(turn_id)
        if not isinstance(marker, str) or not marker:
            raise ValueError(f"turn {turn_id!r} needs a non-empty match marker")
        also = turn.get("match_also")
        if also is not None and (not isinstance(also, str) or not also):
            raise ValueError(f"turn {turn_id!r} match_also must be a non-empty string")
        reply = turn.get("reply")
        if reply is not None and not isinstance(reply, str):
            raise ValueError(f"turn {turn_id!r} reply must be a string")
        tool_call = turn.get("tool_call")
        if tool_call is not None and not isinstance(tool_call, dict):
            raise ValueError(f"turn {turn_id!r} tool_call must be an object")
        tool_calls = turn.get("tool_calls")
        if tool_calls is not None:
            if not isinstance(tool_calls, list) or not tool_calls or not all(isinstance(item, dict) for item in tool_calls):
                raise ValueError(f"turn {turn_id!r} tool_calls must be a non-empty list of objects")
            if tool_call is not None:
                raise ValueError(f"turn {turn_id!r} cannot set both tool_call and tool_calls")
        for gate_key in ("wait_gate", "open_gate"):
            gate_val = turn.get(gate_key)
            if gate_val is not None and (not isinstance(gate_val, str) or not re.fullmatch(r"[A-Za-z0-9._-]+", gate_val)):
                raise ValueError(f"turn {turn_id!r} {gate_key} must be an alphanumeric/._- gate name")
        gate_timeout = turn.get("gate_timeout_s")
        if gate_timeout is not None and (isinstance(gate_timeout, bool) or not isinstance(gate_timeout, (int, float)) or gate_timeout <= 0):
            raise ValueError(f"turn {turn_id!r} gate_timeout_s must be a positive number")
        history = turn.get("reply_from_history")
        if history is not None:
            if not isinstance(history, dict) or not isinstance(history.get("pattern"), str):
                raise ValueError(f"turn {turn_id!r} reply_from_history needs a regex pattern")
            marker = history.get("marker")
            if marker is not None and not isinstance(marker, str):
                raise ValueError(f"turn {turn_id!r} reply_from_history marker must be a string")
            try:
                pattern = re.compile(history["pattern"])
            except re.error as exc:
                raise ValueError(f"turn {turn_id!r} has an invalid history regex") from exc
            group = history.get("group", 0)
            if isinstance(group, bool) or not isinstance(group, (int, str)):
                raise ValueError(f"turn {turn_id!r} has an invalid history group")
            if isinstance(group, int) and group > pattern.groups:
                raise ValueError(f"turn {turn_id!r} history group is not present")
            if isinstance(group, str) and group not in pattern.groupindex:
                raise ValueError(f"turn {turn_id!r} history group is not present")
        usage = turn.get("usage")
        if usage is not None and (
            not isinstance(usage, dict)
            or not usage
            or set(usage) - {"prompt_tokens", "completion_tokens", "cached_tokens"}
            or any(isinstance(v, bool) or not isinstance(v, int) or v < 0 for v in usage.values())
        ):
            raise ValueError(f"turn {turn_id!r} usage takes non-negative prompt_tokens, completion_tokens and cached_tokens")
        error = turn.get("error")
        if error is not None:
            if error not in PROVIDER_ERRORS:
                raise ValueError(f"turn {turn_id!r} error must be one of {PROVIDER_ERRORS}")
            if not isinstance(turn.get("error_message"), str) or not turn["error_message"]:
                raise ValueError(f"turn {turn_id!r} error needs an error_message")
            continue
        pace = turn.get("pace")
        if pace is not None:
            parsed = parse_pacing(pace, where=f"turn {turn_id!r} pace")
            if reply is None and parsed.tokens is None and history is None:
                raise ValueError(f"turn {turn_id!r} pace needs tokens or a reply")
        if reply is None and tool_call is None and tool_calls is None and history is None and pace is None:
            raise ValueError(f"turn {turn_id!r} must contain a reply or tool_call(s)")
    return turns, hashlib.sha256(raw).hexdigest()


def _string_leaves(value: object):
    if isinstance(value, str):
        yield value
    elif isinstance(value, list):
        for item in value:
            yield from _string_leaves(item)
    elif isinstance(value, dict):
        for item in value.values():
            yield from _string_leaves(item)


def _user_text(value: object) -> list[str]:
    found: list[str] = []
    if isinstance(value, dict):
        if value.get("role") == "user":
            found.extend(_string_leaves(value.get("content", value.get("parts"))))
        for item in value.values():
            found.extend(_user_text(item))
    elif isinstance(value, list):
        for item in value:
            found.extend(_user_text(item))
    return found


def _latest_user_marker(value: object) -> str | None:
    for text in reversed(_user_text(value)):
        matches = tuple(SCRIPTED_INPUT_MARKER.finditer(text))
        if matches:
            return matches[-1].group()
    return None


def _has_user_prompt(payload: dict) -> bool:
    return any(text.strip() for text in _user_text(payload)) or (isinstance(payload.get("input"), str) and bool(payload["input"].strip()))


def _responses_tool_result_only(payload: dict) -> bool:
    items = payload.get("input")
    return (
        isinstance(items, list) and bool(items) and all(isinstance(item, dict) and item.get("type") in TOOL_RESULT_TYPES for item in items)
    )


def _latest_input_text(value: object) -> str:
    found: list[str] = []

    def visit(item: object) -> None:
        if isinstance(item, dict):
            role = item.get("role")
            if role in ("user", "tool", "function"):
                found.append("\n".join(_string_leaves(item.get("content", item.get("parts", item.get("output"))))))
                return
            if isinstance(item.get("type"), str) and item["type"] in TOOL_RESULT_TYPES:
                found.append("\n".join(_string_leaves(item)))
                return
            for child in item.values():
                visit(child)
        elif isinstance(item, list):
            for child in item:
                visit(child)

    visit(value)
    if found:
        return found[-1].strip()
    if isinstance(value, dict) and isinstance(value.get("input"), str):
        return value["input"].strip()
    return ""


def _all_input_text(value: object) -> str:
    """Every user, tool and function message's text in the request (not only the latest): for a provider that appends its own
    context after a tool result, so the result is neither the latest message nor in a ``user``-role message."""

    found: list[str] = []

    def visit(item: object) -> None:
        if isinstance(item, dict):
            if item.get("role") in ("user", "tool", "function"):
                found.append("\n".join(_string_leaves(item.get("content", item.get("parts", item.get("output"))))))
                return
            if isinstance(item.get("type"), str) and item["type"] in TOOL_RESULT_TYPES:
                found.append("\n".join(_string_leaves(item)))
                return
            if "functionResponse" in item:  # Gemini: Antigravity sends the result in a `model`-role content
                found.append("\n".join(_string_leaves(item["functionResponse"])))
                return
            for child in item.values():
                visit(child)
        elif isinstance(item, list):
            for child in item:
                visit(child)

    visit(value)
    return "\n".join(found)


def _assistant_history_text(value: object) -> list[str]:
    found: list[str] = []

    def visit(item: object) -> None:
        if isinstance(item, dict):
            if item.get("role") in ("assistant", "model"):
                found.append("\n".join(_string_leaves(item.get("content", item.get("parts", item.get("text"))))))
                return
            for child in item.values():
                visit(child)
        elif isinstance(item, list):
            for child in item:
                visit(child)

    visit(value)
    return found


def _reply_text(payload: dict) -> str:
    request_text = "\n".join(_string_leaves(payload))
    match = PROMPT_MARKER.search(request_text)
    if match:
        reply = match.group(1) + match.group(2)
        if reply.startswith("LH_SERVED_") and re.fullmatch(r"[A-Z0-9_]+", reply):
            return reply
        raise ValueError("served-state marker has an unexpected shape")

    user_text = "\n".join(_user_text(payload)).strip()
    if not user_text and isinstance(payload.get("input"), str):
        user_text = payload["input"].strip()
    if not user_text:
        raise ValueError("generation request contains no user text")
    # Startup probes that send a normal prompt receive request-derived text. The
    # e2e's marker prompt always takes the exact-match branch above.
    return user_text


# The e2e prompt asks for exactly this command through the CLI's own shell tool;
# the marker is answered only once that tool's result comes back, so the turn
# really runs a tool for six seconds before it replies.
TOOL_COMMAND = "sleep 6"
SHELL_TOOL_NAMES = (
    "bash",
    "shell",
    "exec_command",
    "shell_command",
    "run_shell_command",
    "run_command",
)
TOOL_RESULT_TYPES = {
    "tool_result",
    "function_call_output",
    "custom_tool_call_output",
    "local_shell_call_output",
}
# Each prompt (keyed by its marker) is judged on the latest shell call issued
# for it. That call's first result decides its outcome for good: a result
# arriving sooner than the command can run, or reporting a failure, means the
# call failed, was refused, or was backgrounded, and replaying it later never
# turns it into a success. A fresh call starts a fresh outcome, so older
# rejected calls left in the history do not block it.
TOOL_MIN_SECONDS = 6.0
# `sleep 6` prints nothing; a shell result naming a nonzero exit is a failure.
NONZERO_EXIT = re.compile(
    r"\bexit(?:ed)?(?:\s+with)?(?:\s+(?:code|status))?\s*[:=]?\s*(-?[1-9]\d*)\b",
    re.IGNORECASE,
)
EXIT_FIELDS = {
    "exit_code",
    "exitcode",
    "exit_status",
    "exitstatus",
    "returncode",
    "return_code",
}
FAILED_STATUSES = {"error", "failed", "failure"}
_latest: dict[str, tuple[str, float]] = {}  # marker -> (call key, issued at)
_outcomes: dict[str, str | None] = {}  # call key -> failure reason, None when it succeeded
_lock = threading.Lock()


def _issue(marker: str, key: str) -> None:
    with _lock:
        _latest[marker] = (key, time.monotonic())


def _structured_failure(value: object) -> bool:
    if isinstance(value, dict):
        for key, item in value.items():
            lowered = key.lower()
            if lowered in EXIT_FIELDS and isinstance(item, (int, float)) and not isinstance(item, bool) and item != 0:
                return True
            if lowered in ("is_error", "iserror") and item is True:
                return True
            if lowered == "error" and item:
                return True
            if lowered == "status" and isinstance(item, str) and item.lower() in FAILED_STATUSES:
                return True
            if _structured_failure(item):
                return True
    elif isinstance(value, list):
        return any(_structured_failure(item) for item in value)
    return False


def _result_failed(result: dict) -> bool:
    return _structured_failure(result) or any(NONZERO_EXIT.search(text) for text in _string_leaves(result))


def _tool_results(value: object) -> list[tuple[str, bool]]:
    """(what the result answers, failed) for every tool result, in conversation order.

    The first element is "id:<call id>", or "name:<function>" for Gemini, whose
    function calls carry no id the CLI must echo.
    """
    found: list[tuple[str, bool]] = []
    if isinstance(value, dict):
        kind = value.get("type")
        if kind == "tool_result":  # Anthropic Messages
            found.append((f"id:{value.get('tool_use_id')}", _result_failed(value)))
        elif isinstance(kind, str) and kind in TOOL_RESULT_TYPES:  # Responses
            found.append((f"id:{value.get('call_id')}", _result_failed(value)))
        elif value.get("role") == "tool":  # Chat Completions
            found.append((f"id:{value.get('tool_call_id')}", _result_failed(value)))
        response = value.get("functionResponse")
        if isinstance(response, dict):  # Gemini
            found.append((f"name:{response.get('name')}", _result_failed(response)))
        for item in value.values():
            found.extend(_tool_results(item))
    elif isinstance(value, list):
        for item in value:
            found.extend(_tool_results(item))
    return found


def _answers(call_key: str, result_key: str) -> bool:
    if call_key.startswith("gemini:"):
        return result_key == "name:" + call_key.split(":", 2)[1]
    return call_key == result_key


def _round_trip_failure(marker: str, results: list[tuple[str, bool]]) -> str | None:
    """Why this prompt's latest shell call did not complete, or None when it did."""
    now = time.monotonic()
    with _lock:
        latest = _latest.get(marker)
        if latest is None:
            return "no shell call was issued for this prompt"
        call_key, issued_at = latest
        answering = [failed for result_key, failed in results if _answers(call_key, result_key)]
        if not answering:
            return "no tool result answers the shell call issued for this prompt"
        failed = any(answering)
        if call_key not in _outcomes:
            elapsed = now - issued_at
            if failed:
                _outcomes[call_key] = "the shell call reported an error or a nonzero exit"
            elif elapsed < TOOL_MIN_SECONDS:
                _outcomes[call_key] = f"the shell call returned after {elapsed:.1f} s, before '{TOOL_COMMAND}' could finish"
            else:
                _outcomes[call_key] = None
        return _outcomes[call_key]


def _declared_tools(payload: dict) -> list[tuple[str, dict]]:
    """(name, JSON schema) for every function tool, across the four wire shapes."""
    found: list[tuple[str, dict]] = []
    for tool in payload.get("tools") or []:
        if not isinstance(tool, dict):
            continue
        if isinstance(tool.get("function"), dict):  # Chat Completions
            found.append(
                (
                    str(tool["function"].get("name", "")),
                    tool["function"].get("parameters") or {},
                )
            )
        elif "input_schema" in tool:  # Anthropic Messages
            found.append((str(tool.get("name", "")), tool.get("input_schema") or {}))
        elif isinstance(tool.get("functionDeclarations"), list):  # Gemini
            for decl in tool["functionDeclarations"]:
                schema = decl.get("parametersJsonSchema") or decl.get("parameters") or {}
                found.append((str(decl.get("name", "")), schema))
        elif tool.get("type") == "function":  # Responses
            found.append((str(tool.get("name", "")), tool.get("parameters") or {}))
        elif tool.get("type") == "namespace":  # Responses: a group of functions the model calls as `namespace` + `name`
            for inner in tool.get("tools") or []:
                if isinstance(inner, dict) and inner.get("type") == "function":
                    found.append((str(inner.get("name", "")), inner.get("parameters") or {}))
    return found


def _tool_namespace(payload: dict, name: str) -> str | None:
    """The namespace a Responses function tool lives in, if it is offered inside one."""
    for tool in payload.get("tools") or []:
        if isinstance(tool, dict) and tool.get("type") == "namespace":
            if any(isinstance(inner, dict) and inner.get("name") == name for inner in tool.get("tools") or []):
                return str(tool.get("name"))
    return None


def _shell_call(
    payload: dict,
    command: str = TOOL_COMMAND,
    preferred_name: str | None = None,
    overrides: dict | None = None,
) -> tuple[str, dict]:
    tools = _declared_tools(payload)
    by_name = {name.lower(): (name, schema) for name, schema in tools}
    if preferred_name and preferred_name.lower() in by_name:
        name, schema = by_name[preferred_name.lower()]
    else:
        for wanted in SHELL_TOOL_NAMES:
            if wanted in by_name:
                name, schema = by_name[wanted]
                break
        else:
            raise ValueError(f"no shell tool offered; tools: {sorted(by_name)}")
    props = schema.get("properties") or {}
    print(f"shell tool {name}: {json.dumps(schema, sort_keys=True)[:2000]}", flush=True)
    lowered = {k.lower(): k for k in props}
    key = next((lowered[k] for k in ("command", "cmd", "commandline") if k in lowered), None)
    if key is None:
        raise ValueError(f"shell tool {name!r} has no command parameter: {sorted(props)}")
    args: dict = dict(overrides or {})
    args[key] = ["bash", "-lc", command] if props[key].get("type") == "array" else command
    for required in schema.get("required") or []:
        if required in args:
            continue
        kind = (props.get(required) or {}).get("type")
        lname = required.lower()
        if kind == "boolean":
            args[required] = not any(word in lname for word in ("background", "async"))
        elif kind in ("integer", "number"):
            args[required] = 30_000
        elif lname in ("cwd", "workdir", "working_directory", "directory", "dir"):
            args[required] = "."
        else:
            args[required] = "Wait six seconds"
    return name, args


def _is_custom_tool(payload: dict, name: str) -> bool:
    """True when a Responses request offers `name` as a freeform (custom) tool, whose call carries a string `input`."""
    return any(isinstance(t, dict) and t.get("type") == "custom" and t.get("name") == name for t in payload.get("tools") or [])


def _scripted_tool_call(payload: dict, spec: dict) -> tuple[str, dict]:
    name = spec.get("name")
    if spec.get("type") == "custom":
        # Codex's code mode offers its tools only through one freeform `exec` tool that takes JavaScript.
        if not isinstance(name, str) or not _is_custom_tool(payload, name):
            raise ValueError(f"scripted custom tool {name!r} is not offered as a custom tool")
        if not isinstance(spec.get("input"), str):
            raise ValueError("scripted custom tool_call needs a string input")
        return name, {"input": spec["input"]}
    arguments = spec.get("arguments") or {}
    if not isinstance(arguments, dict):
        raise ValueError("scripted tool_call arguments must be an object")
    command = spec.get("command")
    if command is None:
        command = next(
            (value for key, value in arguments.items() if key.lower() in ("command", "cmd", "commandline")),
            None,
        )
    is_shell = spec.get("type") == "shell" or (
        spec.get("type") is None and (name is None or (isinstance(name, str) and name.lower() in SHELL_TOOL_NAMES))
    )
    if is_shell:
        if not isinstance(command, str):
            raise ValueError("scripted shell tool_call needs a string command")
        overrides = {key: value for key, value in arguments.items() if key.lower() not in ("command", "cmd", "commandline")}
        return _shell_call(
            payload,
            command,
            preferred_name=name if isinstance(name, str) else None,
            overrides=overrides,
        )
    offered = {tool_name for tool_name, _schema in _declared_tools(payload)}
    if isinstance(name, str) and name in offered:
        schema = next(schema for tool_name, schema in _declared_tools(payload) if tool_name == name)
        print(f"scripted tool {name}: {json.dumps(schema, sort_keys=True)[:2000]}", flush=True)
    if not isinstance(name, str) or name not in offered:
        raise ValueError(f"scripted tool {name!r} is not among offered tools: {sorted(offered)}")
    return name, arguments


def _history_value(payload: dict, spec: dict) -> str:
    marker = spec.get("marker")
    pattern = re.compile(spec["pattern"])
    group = spec.get("group", 0)
    for text in reversed(_assistant_history_text(payload)):
        if isinstance(marker, str) and marker not in text:
            continue
        match = pattern.search(text)
        if match:
            try:
                return match.group(group)
            except (IndexError, KeyError) as exc:
                raise ValueError("reply_from_history group is not present") from exc
    raise ValueError("reply_from_history pattern did not match assistant history")


def _scripted_plan(payload: dict, turns: list[dict]) -> GenerationPlan | None:
    latest = _latest_input_text(payload)
    any_user = "\n".join(_user_text(payload))
    for turn in turns:
        # "any_user" matches the marker anywhere in the user messages, for a provider whose last user message is
        # context it appended after the person's prompt (Antigravity). "any_text" matches any text the request carries
        # but the tool definitions, the model's own earlier turns and system-role messages included: Claude gives a
        # mid-turn steer to the model as a system message (its PostToolUse hook context).
        scope = turn.get("match_scope")
        if scope == "any_text":
            haystack = "\n".join(_string_leaves({key: value for key, value in payload.items() if key != "tools"}))
        else:
            haystack = any_user if scope == "any_user" else _all_input_text(payload) if scope == "any_input" else latest
        if turn["match"] not in haystack:
            continue
        if turn.get("error") is not None:
            return GenerationPlan(None, None, turn["id"], error=turn["error"], error_message=turn["error_message"])
        # A marker that is not the cell's own (a provider's tool result, the same for every cell in the script) names
        # the cell with a second one that must be somewhere in the request.
        if turn.get("match_also") and turn["match_also"] not in _all_input_text(payload):
            continue
        reply = turn.get("reply")
        history = turn.get("reply_from_history")
        if history is not None:
            value = _history_value(payload, history)
            reply = reply.replace("{{history}}", value) if reply is not None else value
        if isinstance(reply, str) and "{{input_marker}}" in reply:
            marker = _latest_user_marker(payload)
            if marker is None:
                raise ValueError("scripted reply input-marker template has no matching marker in a user message")
            reply = reply.replace("{{input_marker}}", marker)
        tool_spec = turn.get("tool_call")
        tool_specs = turn.get("tool_calls")
        if tool_specs is not None:
            resolved_calls = tuple(_scripted_tool_call(payload, spec) for spec in tool_specs)
            tool_call = resolved_calls[0]
        elif tool_spec is not None:
            tool_call = _scripted_tool_call(payload, tool_spec)
            resolved_calls = (tool_call,)
        else:
            tool_call = None
            resolved_calls = ()
        pace = parse_pacing(turn["pace"]) if turn.get("pace") is not None else None
        if pace is not None and reply is None:
            reply = paced_text(pace)
        return GenerationPlan(
            reply,
            tool_call,
            turn["id"],
            pace,
            tool_calls=resolved_calls,
            wait_gate=turn.get("wait_gate"),
            gate_timeout_s=float(turn.get("gate_timeout_s") or 30.0),
            open_gate=turn.get("open_gate"),
            usage=turn.get("usage"),
        )
    return None


def _default_generation_plan(payload: dict) -> GenerationPlan:
    """Reconstruct the old served-state default response from its request."""
    text = _reply_text(payload)
    if not text.startswith("LH_SERVED_"):
        return GenerationPlan(text, None)
    if not payload.get("tools"):
        return GenerationPlan("Console served-state check", None)
    results = _tool_results({key: value for key, value in payload.items() if key != "tools"})
    if not results:
        return GenerationPlan(None, _shell_call(payload))
    failure = _round_trip_failure(text, results)
    if failure:
        print(f"round trip failed: {failure}", flush=True)
        return GenerationPlan(f"LH_TOOL_ROUND_TRIP_FAILED: {failure}", None)
    return GenerationPlan(text, None)


def _openai_usage(scripted: dict[str, int] | None = None) -> dict[str, Any]:
    if not scripted:
        return {
            "prompt_tokens": INPUT_TOKENS,
            "completion_tokens": OUTPUT_TOKENS,
            "total_tokens": TOTAL_TOKENS,
        }
    prompt = scripted.get("prompt_tokens", INPUT_TOKENS)
    completion = scripted.get("completion_tokens", OUTPUT_TOKENS)
    usage: dict[str, Any] = {"prompt_tokens": prompt, "completion_tokens": completion, "total_tokens": prompt + completion}
    if scripted.get("cached_tokens"):
        usage["prompt_tokens_details"] = {"cached_tokens": scripted["cached_tokens"]}
    return usage


def _response_object(response_id: str, model: str, text: str, *, status: str) -> dict:
    part = {"type": "output_text", "text": text, "annotations": []}
    message = {
        "id": f"msg_{response_id}",
        "type": "message",
        "role": "assistant",
        "content": [part],
        "status": "completed" if status == "completed" else "in_progress",
    }
    return {
        "id": response_id,
        "object": "response",
        "created_at": int(time.time()),
        "status": status,
        "error": None,
        "incomplete_details": None,
        "instructions": None,
        "max_output_tokens": None,
        "model": model,
        "output": [message] if status == "completed" else [],
        "parallel_tool_calls": False,
        "previous_response_id": None,
        "reasoning": {"effort": None, "summary": None},
        "store": False,
        "temperature": 1.0,
        "text": {"format": {"type": "text"}},
        "tool_choice": "auto",
        "tools": [],
        "top_p": 1.0,
        "truncation": "disabled",
        "usage": (
            {
                "input_tokens": INPUT_TOKENS,
                "input_tokens_details": {"cached_tokens": 0},
                "output_tokens": OUTPUT_TOKENS,
                "output_tokens_details": {"reasoning_tokens": 0},
                "total_tokens": TOTAL_TOKENS,
            }
            if status == "completed"
            else None
        ),
        "user": None,
    }


class MockHandler(BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    server_version = "LonghouseMockLLM/1"

    def log_message(self, _format: str, *_args: object) -> None:
        return

    def _send_json(self, status: int, payload: dict, *, model_request_id: int | None = None) -> None:
        try:
            body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
            self.send_response(status)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(body)))
            self.send_header("Connection", "close")
            self.end_headers()
            if model_request_id is not None:
                if 200 <= status < 300:
                    self.server.mark_model_request_served(model_request_id)
                else:
                    self.server.mark_model_request_failed(model_request_id)
            self.wfile.write(body)
        except Exception:
            if model_request_id is not None:
                self.server.mark_model_request_failed(model_request_id)
            raise
        finally:
            self.close_connection = True

    def _send_sse(
        self,
        frames: list[tuple],
        *,
        model_request_id: int | None = None,
    ) -> None:
        try:
            self.send_response(200)
            self.send_header("Content-Type", "text/event-stream; charset=utf-8")
            self.send_header("Cache-Control", "no-cache")
            self.send_header("Connection", "close")
            self.end_headers()
            if model_request_id is not None and not frames:
                self.server.mark_model_request_served(model_request_id)
            started = time.monotonic()
            for index, frame in enumerate(frames):
                event, data = frame[0], frame[1]
                at = frame[2] if len(frame) > 2 else 0.0
                wait = started + at - time.monotonic()
                if wait > 0:
                    time.sleep(wait)
                if model_request_id is not None and index == len(frames) - 1:
                    self.server.mark_model_request_served(model_request_id)
                if event:
                    self.wfile.write(f"event: {event}\n".encode())
                encoded = data if isinstance(data, str) else json.dumps(data, separators=(",", ":"))
                self.wfile.write(f"data: {encoded}\n\n".encode())
                self.wfile.flush()
                if at > 0 or getattr(self.server, "log_all_frames", False):
                    self.server.log_paced_frame(time.monotonic(), encoded)
        except (BrokenPipeError, ConnectionResetError):
            if model_request_id is not None:
                self.server.mark_model_request_failed(model_request_id)
        except Exception:
            if model_request_id is not None:
                self.server.mark_model_request_failed(model_request_id)
            raise
        finally:
            self.close_connection = True

    def _send_model_json(self, payload: dict, turn_id: str | None) -> None:
        request_id = self.server.begin_model_request(turn_id)
        self._send_json(200, payload, model_request_id=request_id)

    def _send_model_sse(self, frames: list[tuple], turn_id: str | None) -> None:
        request_id = self.server.begin_model_request(turn_id)
        self._send_sse(frames, model_request_id=request_id)

    def _read_json(self) -> dict:
        size = int(self.headers.get("Content-Length", "0"))
        if size < 0 or size > 10_000_000:
            raise ValueError("request body is too large")
        raw = self.rfile.read(size)
        try:
            payload = json.loads(raw)
        except (json.JSONDecodeError, UnicodeDecodeError) as exc:
            raise ValueError("request body is not JSON") from exc
        if not isinstance(payload, dict):
            raise ValueError("request body must be a JSON object")
        return payload

    def _generation_plan(self, payload: dict) -> GenerationPlan:
        plan = _scripted_plan(payload, self.server.script_turns)
        if plan is None:
            if self.server.script_sha256 is not None and _responses_tool_result_only(payload):
                raise ValueError("scripted Responses tool-result continuation did not match a fixture turn")
            plan = _default_generation_plan(payload)
        if plan.wait_gate:
            self.server.wait_gate(plan.wait_gate, timeout_s=plan.gate_timeout_s)
        return plan

    def _answered_with_error(self, plan: GenerationPlan, flavor: str) -> bool:
        """Answer a turn scripted to fail the way the provider's vendor fails; True when it was one."""

        if plan.error is None:
            return False
        request_id = self.server.begin_model_request(plan.turn_id)
        # The scripted answer was given: a harness counts it with the replies it served.
        self.server.mark_model_request_served(request_id, error=plan.error)
        print(f"POST {flavor} -> scripted {plan.error} error", flush=True)
        if plan.error == "network":
            # No answer at all: the connection closes under the request.
            self.close_connection = True
            with contextlib.suppress(OSError):
                self.connection.shutdown(socket.SHUT_RDWR)
            return True
        status, body, headers = provider_error_response(flavor, plan.error, plan.error_message or "")
        encoded = json.dumps(body, separators=(",", ":")).encode("utf-8")
        self.send_response(status)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(encoded)))
        for name, value in headers.items():
            self.send_header(name, value)
        self.send_header("Connection", "close")
        self.end_headers()
        self.wfile.write(encoded)
        self.close_connection = True
        return True

    def _finish_plan(
        self,
        plan: GenerationPlan,
        payload: dict,
        emitted_calls: list[dict[str, Any]] | None = None,
    ) -> None:
        self.server.record_ledger_turn(plan=plan, payload=payload, emitted_calls=emitted_calls or [])
        if plan.open_gate:
            self.server.open_gate(plan.open_gate)

    def do_HEAD(self) -> None:
        self.send_response(200)
        self.send_header("Content-Length", "0")
        self.send_header("Connection", "close")
        self.end_headers()
        self.close_connection = True

    def do_GET(self) -> None:
        path = urlsplit(self.path).path
        if path == "/_scripted_model/receipt":
            self._send_json(200, self.server.receipt())
            return
        if path == "/_scripted_model/ledger":
            self._send_json(200, self.server.ledger())
            return
        if path == "/_scripted_model/gates":
            self._send_json(200, self.server.gates_status())
            return
        if path in {"/", "/healthz", "/api/hello", "/v1/oauth/hello"}:
            self._send_json(200, {"status": "ok"})
            return
        if path.endswith("/models"):
            if "/v1beta/" in path:
                self._send_json(200, self._gemini_models())
            else:
                self._send_json(200, self._models())
            return
        self._send_json(
            404,
            {"error": {"message": "unsupported fake endpoint", "type": "not_found"}},
        )

    def do_POST(self) -> None:
        path = urlsplit(self.path).path
        try:
            gate_match = re.fullmatch(r"/_scripted_model/gates/([A-Za-z0-9._-]+)/open", path)
            if gate_match:
                gate_name = gate_match.group(1)
                self.server.open_gate(gate_name)
                self._send_json(200, {"gate": gate_name, "opened": True})
                return
            payload = self._read_json()
            dump_dir = getattr(self.server, "dump_dir", None)
            if dump_dir is not None:  # opt-in debugging: every request body, one file each, in arrival order
                (dump_dir / f"{int(time.time() * 1000)}-{uuid4().hex[:6]}.json").write_text(json.dumps({"path": path, "payload": payload}))
            if path.endswith("/messages/count_tokens"):
                self._send_json(200, {"input_tokens": INPUT_TOKENS})
                return
            if path.endswith("/messages"):
                self._anthropic(payload)
                return
            if path.endswith("/responses"):
                self._responses(payload)
                return
            if path.endswith("/chat/completions"):
                self._chat_completions(payload)
                return
            gemini = GEMINI_GENERATE.search(path)
            if gemini:
                model = unquote(gemini.group(1))
                method = gemini.group(2)
                if method == "countTokens":
                    self._send_json(200, {"totalTokens": INPUT_TOKENS, "cachedContentTokenCount": 0})
                else:
                    self._gemini(payload, model, stream=method == "streamGenerateContent")
                return
        except TimeoutError as exc:
            print(f"POST {path} -> 504 {exc}", flush=True)
            self._send_json(504, {"error": {"message": str(exc), "type": "gate_timeout"}})
            return
        except ValueError as exc:
            print(f"POST {path} -> 400 {exc}", flush=True)
            self._send_json(400, {"error": {"message": str(exc), "type": "invalid_request_error"}})
            return
        self._send_json(
            404,
            {"error": {"message": "unsupported fake endpoint", "type": "not_found"}},
        )

    @staticmethod
    def _models() -> dict:
        model = {
            "id": "mock-model",
            "object": "model",
            "created": 0,
            "owned_by": "longhouse",
            "type": "model",
            "display_name": "Longhouse Mock Model",
            "created_at": "2026-01-01T00:00:00Z",
        }
        return {
            "data": [model],
            "has_more": False,
            "first_id": model["id"],
            "last_id": model["id"],
        }

    @staticmethod
    def _gemini_models() -> dict:
        return {
            "models": [
                {
                    "name": "models/mock-model",
                    "version": "1",
                    "displayName": "Longhouse Mock Model",
                    "inputTokenLimit": 200000,
                    "outputTokenLimit": 8192,
                    "supportedGenerationMethods": [
                        "generateContent",
                        "streamGenerateContent",
                        "countTokens",
                    ],
                }
            ],
            "nextPageToken": "",
        }

    def _responses(self, payload: dict) -> None:
        plan = self._generation_plan(payload)
        if self._answered_with_error(plan, "openai"):
            return
        calls = plan.effective_tool_calls()
        kind = "tool" if calls else "text"
        print(
            f"POST /responses -> {kind} {','.join(c[0] for c in calls)}",
            flush=True,
        )
        if calls:
            emitted = self._responses_tools(payload, calls, text=plan.text, turn_id=plan.turn_id, pace=plan.pace)
            self._finish_plan(plan, payload, emitted)
            return
        text = plan.text or ""
        pace = plan.pace
        model = str(payload.get("model") or "mock-model")
        response_id = f"resp_{uuid4().hex}"
        if not payload.get("stream", True):
            self._send_model_json(_response_object(response_id, model, text, status="completed"), plan.turn_id)
            self._finish_plan(plan, payload)
            return

        ro = 1 if _reasoning_on(pace) else 0
        item_id = f"msg_{uuid4().hex}"
        created = _response_object(response_id, model, text, status="in_progress")
        message = {
            "id": item_id,
            "type": "message",
            "role": "assistant",
            "content": [],
            "status": "in_progress",
        }
        part = {"type": "output_text", "text": "", "annotations": []}
        final_message = {
            **message,
            "content": [{"type": "output_text", "text": text, "annotations": []}],
            "status": "completed",
        }
        final_response = _response_object(response_id, model, text, status="completed")
        final_response["output"] = [final_message]
        chunks = _text_chunks(text, pace)
        frames: list[tuple] = [
            ("response.created", {"type": "response.created", "response": created}),
            (
                "response.in_progress",
                {"type": "response.in_progress", "response": created},
            ),
            (
                "response.output_item.added",
                {
                    "type": "response.output_item.added",
                    "output_index": ro,
                    "item": message,
                },
            ),
            (
                "response.content_part.added",
                {
                    "type": "response.content_part.added",
                    "item_id": item_id,
                    "output_index": ro,
                    "content_index": 0,
                    "part": part,
                },
            ),
        ]
        if ro:
            reasoning_frames, reasoning_item = _responses_reasoning_frames(pace)
            frames[2:2] = reasoning_frames
            final_response["output"] = [reasoning_item, final_message]
        frames.extend(
            (
                "response.output_text.delta",
                {
                    "type": "response.output_text.delta",
                    "item_id": item_id,
                    "output_index": ro,
                    "content_index": 0,
                    "delta": chunk,
                },
                at,
            )
            for chunk, at in chunks
        )
        frames.extend(
            [
                (
                    "response.output_text.done",
                    {
                        "type": "response.output_text.done",
                        "item_id": item_id,
                        "output_index": ro,
                        "content_index": 0,
                        "text": text,
                    },
                ),
                (
                    "response.content_part.done",
                    {
                        "type": "response.content_part.done",
                        "item_id": item_id,
                        "output_index": ro,
                        "content_index": 0,
                        "part": {
                            "type": "output_text",
                            "text": text,
                            "annotations": [],
                        },
                    },
                ),
                (
                    "response.output_item.done",
                    {
                        "type": "response.output_item.done",
                        "output_index": ro,
                        "item": final_message,
                    },
                ),
                (
                    "response.completed",
                    {"type": "response.completed", "response": final_response},
                ),
            ]
        )
        self._send_model_sse(frames, plan.turn_id)
        self._finish_plan(plan, payload)

    def _anthropic(self, payload: dict) -> None:
        plan = self._generation_plan(payload)
        if self._answered_with_error(plan, "anthropic"):
            return
        calls = plan.effective_tool_calls()
        kind = "tool" if calls else "text"
        print(
            f"POST /messages -> {kind} {','.join(c[0] for c in calls)}",
            flush=True,
        )
        if calls:
            emitted = self._anthropic_tools(payload, calls, text=plan.text, turn_id=plan.turn_id, pace=plan.pace)
            self._finish_plan(plan, payload, emitted)
            return
        text = plan.text or ""
        pace = plan.pace
        model = str(payload.get("model") or "mock-model")
        message_id = f"msg_{uuid4().hex}"
        message = {
            "id": message_id,
            "type": "message",
            "role": "assistant",
            "content": [{"type": "text", "text": text}],
            "model": model,
            "stop_reason": "end_turn",
            "stop_sequence": None,
            "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS},
        }
        if not payload.get("stream", False):
            self._send_model_json(message, plan.turn_id)
            self._finish_plan(plan, payload)
            return
        ti = 1 if _reasoning_on(pace) and _thinking_requested(payload) else 0
        chunks = _text_chunks(text, pace)
        frames: list[tuple] = [
            (
                "message_start",
                {
                    "type": "message_start",
                    "message": {
                        **message,
                        "content": [],
                        "stop_reason": None,
                        "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": 0},
                    },
                },
            ),
            (
                "content_block_start",
                {
                    "type": "content_block_start",
                    "index": ti,
                    "content_block": {"type": "text", "text": ""},
                },
            ),
        ]
        if ti:
            frames[1:1] = _anthropic_thinking_frames(pace)
        frames.extend(
            (
                "content_block_delta",
                {
                    "type": "content_block_delta",
                    "index": ti,
                    "delta": {"type": "text_delta", "text": chunk},
                },
                at,
            )
            for chunk, at in chunks
        )
        frames.extend(
            [
                ("content_block_stop", {"type": "content_block_stop", "index": ti}),
                (
                    "message_delta",
                    {
                        "type": "message_delta",
                        "delta": {"stop_reason": "end_turn", "stop_sequence": None},
                        "usage": {"output_tokens": OUTPUT_TOKENS},
                    },
                ),
                ("message_stop", {"type": "message_stop"}),
            ]
        )
        self._send_model_sse(frames, plan.turn_id)
        self._finish_plan(plan, payload)

    def _chat_completions(self, payload: dict) -> None:
        plan = self._generation_plan(payload)
        if self._answered_with_error(plan, "openai"):
            return
        calls = plan.effective_tool_calls()
        kind = "tool" if calls else "text"
        print(
            f"POST /chat/completions -> {kind} {','.join(c[0] for c in calls)}",
            flush=True,
        )
        if calls:
            emitted = self._chat_tools(payload, calls, text=plan.text, turn_id=plan.turn_id, pace=plan.pace, usage=plan.usage)
            self._finish_plan(plan, payload, emitted)
            return
        text = plan.text or ""
        pace = plan.pace
        model = str(payload.get("model") or "mock-model")
        completion_id = f"chatcmpl_{uuid4().hex}"
        created = int(time.time())
        if not payload.get("stream", False):
            self._send_model_json(
                {
                    "id": completion_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "message": {"role": "assistant", "content": text},
                            "finish_reason": "stop",
                        }
                    ],
                    "usage": _openai_usage(plan.usage),
                },
                plan.turn_id,
            )
            self._finish_plan(plan, payload)
            return
        chunks = _text_chunks(text, pace)
        frames: list[tuple] = [
            (
                None,
                {
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "delta": {"role": "assistant"},
                            "finish_reason": None,
                        }
                    ],
                },
            )
        ]
        if pace is not None:
            frames.extend(
                (
                    None,
                    {
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{"index": 0, "delta": {"reasoning_content": chunk}, "finish_reason": None}],
                    },
                    at,
                )
                for chunk, at in reasoning_chunks(pace)
            )
        frames.extend(
            (
                None,
                {
                    "id": completion_id,
                    "object": "chat.completion.chunk",
                    "created": created,
                    "model": model,
                    "choices": [{"index": 0, "delta": {"content": chunk}, "finish_reason": None}],
                },
                at,
            )
            for chunk, at in chunks
        )
        frames.extend(
            [
                (
                    None,
                    {
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "stop"}],
                    },
                ),
                (
                    None,
                    {
                        "id": completion_id,
                        "object": "chat.completion.chunk",
                        "created": created,
                        "model": model,
                        "choices": [],
                        "usage": _openai_usage(plan.usage),
                    },
                ),
                (None, "[DONE]"),
            ]
        )
        self._send_model_sse(frames, plan.turn_id)
        self._finish_plan(plan, payload)

    def _responses_tools(
        self,
        payload: dict,
        tool_calls: tuple[tuple[str, dict], ...],
        *,
        text: str | None = None,
        turn_id: str | None = None,
        pace: Pacing | None = None,
    ) -> list[dict[str, Any]]:
        model = str(payload.get("model") or "mock-model")
        response_id = f"resp_{uuid4().hex}"
        built_calls: list[tuple[dict[str, Any], bool, str]] = []
        emitted: list[dict[str, Any]] = []
        for name, args in tool_calls:
            custom = _is_custom_tool(payload, name)
            arguments = args["input"] if custom else json.dumps(args)
            if custom:
                call: dict[str, Any] = {
                    "id": f"ctc_{uuid4().hex}",
                    "type": "custom_tool_call",
                    "call_id": f"call_{uuid4().hex}",
                    "name": name,
                    "input": arguments,
                    "status": "completed",
                }
            else:
                call = {
                    "id": f"fc_{uuid4().hex}",
                    "type": "function_call",
                    "call_id": f"call_{uuid4().hex}",
                    "name": name,
                    "arguments": arguments,
                    "status": "completed",
                }
                namespace = _tool_namespace(payload, name)
                if namespace:
                    call["namespace"] = namespace
            if turn_id is None and _has_user_prompt(payload):
                _issue(_reply_text(payload), f"id:{call['call_id']}")
            built_calls.append((call, custom, arguments))
            emitted.append({"call_id": call["call_id"], "name": name, "arguments": args})
        text_item = {
            "id": f"msg_{response_id}",
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": text, "annotations": []}],
            "status": "completed",
        }
        final = _response_object(response_id, model, text or "", status="completed")
        if len(built_calls) > 1:
            final["parallel_tool_calls"] = True
        final["output"] = ([text_item] if text is not None else []) + [call for call, _, _ in built_calls]
        if not payload.get("stream", True):
            self._send_model_json(final, turn_id)
            return emitted

        created = _response_object(response_id, model, text or "", status="in_progress")
        if len(built_calls) > 1:
            created["parallel_tool_calls"] = True
        ro = 1 if _reasoning_on(pace) and text is not None else 0
        call_index = (1 if text is not None else 0) + ro
        frames: list[tuple] = [
            ("response.created", {"type": "response.created", "response": created}),
            (
                "response.in_progress",
                {"type": "response.in_progress", "response": created},
            ),
        ]
        if ro:
            reasoning_frames, reasoning_item = _responses_reasoning_frames(pace)
            frames.extend(reasoning_frames)
            final["output"] = [reasoning_item, *final["output"]]
        if text is not None:
            item_id = text_item["id"]
            message = {**text_item, "content": [], "status": "in_progress"}
            part = {"type": "output_text", "text": "", "annotations": []}
            chunks = _text_chunks(text, pace)
            frames.extend(
                [
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": ro,
                            "item": message,
                        },
                    ),
                    (
                        "response.content_part.added",
                        {
                            "type": "response.content_part.added",
                            "item_id": item_id,
                            "output_index": ro,
                            "content_index": 0,
                            "part": part,
                        },
                    ),
                ]
            )
            frames.extend(
                (
                    "response.output_text.delta",
                    {
                        "type": "response.output_text.delta",
                        "item_id": item_id,
                        "output_index": ro,
                        "content_index": 0,
                        "delta": chunk,
                    },
                    at,
                )
                for chunk, at in chunks
            )
            frames.extend(
                [
                    (
                        "response.output_text.done",
                        {
                            "type": "response.output_text.done",
                            "item_id": item_id,
                            "output_index": ro,
                            "content_index": 0,
                            "text": text,
                        },
                    ),
                    (
                        "response.content_part.done",
                        {
                            "type": "response.content_part.done",
                            "item_id": item_id,
                            "output_index": ro,
                            "content_index": 0,
                            "part": {
                                "type": "output_text",
                                "text": text,
                                "annotations": [],
                            },
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": ro,
                            "item": text_item,
                        },
                    ),
                ]
            )
        for offset, (call, custom, arguments) in enumerate(built_calls):
            out_idx = call_index + offset
            ref = {"item_id": call["id"], "output_index": out_idx}
            field, kind = ("input", "custom_tool_call_input") if custom else ("arguments", "function_call_arguments")
            frames.extend(
                [
                    (
                        "response.output_item.added",
                        {
                            "type": "response.output_item.added",
                            "output_index": out_idx,
                            "item": {**call, field: "", "status": "in_progress"},
                        },
                    ),
                    (
                        f"response.{kind}.delta",
                        {
                            "type": f"response.{kind}.delta",
                            **ref,
                            "delta": arguments,
                        },
                    ),
                    (
                        f"response.{kind}.done",
                        {
                            "type": f"response.{kind}.done",
                            **ref,
                            field: arguments,
                        },
                    ),
                    (
                        "response.output_item.done",
                        {
                            "type": "response.output_item.done",
                            "output_index": out_idx,
                            "item": call,
                        },
                    ),
                ]
            )
        frames.append(("response.completed", {"type": "response.completed", "response": final}))
        self._send_model_sse(frames, turn_id)
        return emitted

    def _anthropic_tools(
        self,
        payload: dict,
        tool_calls: tuple[tuple[str, dict], ...],
        *,
        text: str | None = None,
        turn_id: str | None = None,
        pace: Pacing | None = None,
    ) -> list[dict[str, Any]]:
        model = str(payload.get("model") or "mock-model")
        blocks: list[dict[str, Any]] = []
        emitted: list[dict[str, Any]] = []
        for name, args in tool_calls:
            block = {
                "type": "tool_use",
                "id": f"toolu_{uuid4().hex}",
                "name": name,
                "input": args,
            }
            if turn_id is None and _has_user_prompt(payload):
                _issue(_reply_text(payload), f"id:{block['id']}")
            blocks.append(block)
            emitted.append({"call_id": block["id"], "name": name, "arguments": args})
        content = ([{"type": "text", "text": text}] if text is not None else []) + blocks
        message = {
            "id": f"msg_{uuid4().hex}",
            "type": "message",
            "role": "assistant",
            "content": content,
            "model": model,
            "stop_reason": "tool_use",
            "stop_sequence": None,
            "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": OUTPUT_TOKENS},
        }
        if not payload.get("stream", False):
            self._send_model_json(message, turn_id)
            return emitted
        start = {
            **message,
            "content": [],
            "stop_reason": None,
            "usage": {"input_tokens": INPUT_TOKENS, "output_tokens": 0},
        }
        frames: list[tuple] = [("message_start", {"type": "message_start", "message": start})]
        tool_index = 0
        ti = 1 if _reasoning_on(pace) and text is not None and _thinking_requested(payload) else 0
        if ti:
            frames.extend(_anthropic_thinking_frames(pace))
            tool_index = 1
        if text is not None:
            chunks = _text_chunks(text, pace)
            frames.append(
                (
                    "content_block_start",
                    {
                        "type": "content_block_start",
                        "index": ti,
                        "content_block": {"type": "text", "text": ""},
                    },
                )
            )
            frames.extend(
                (
                    "content_block_delta",
                    {
                        "type": "content_block_delta",
                        "index": ti,
                        "delta": {"type": "text_delta", "text": chunk},
                    },
                    at,
                )
                for chunk, at in chunks
            )
            frames.append(("content_block_stop", {"type": "content_block_stop", "index": ti}))
            tool_index = ti + 1
        for offset, (block, (_name, args)) in enumerate(zip(blocks, tool_calls, strict=True)):
            idx = tool_index + offset
            frames.extend(
                [
                    (
                        "content_block_start",
                        {
                            "type": "content_block_start",
                            "index": idx,
                            "content_block": {**block, "input": {}},
                        },
                    ),
                    (
                        "content_block_delta",
                        {
                            "type": "content_block_delta",
                            "index": idx,
                            "delta": {
                                "type": "input_json_delta",
                                "partial_json": json.dumps(args),
                            },
                        },
                    ),
                    (
                        "content_block_stop",
                        {"type": "content_block_stop", "index": idx},
                    ),
                ]
            )
        frames.extend(
            [
                (
                    "message_delta",
                    {
                        "type": "message_delta",
                        "delta": {"stop_reason": "tool_use", "stop_sequence": None},
                        "usage": {"output_tokens": OUTPUT_TOKENS},
                    },
                ),
                ("message_stop", {"type": "message_stop"}),
            ]
        )
        self._send_model_sse(frames, turn_id)
        return emitted

    def _chat_tools(
        self,
        payload: dict,
        tool_calls: tuple[tuple[str, dict], ...],
        *,
        text: str | None = None,
        turn_id: str | None = None,
        pace: Pacing | None = None,
        usage: dict[str, int] | None = None,
    ) -> list[dict[str, Any]]:
        model = str(payload.get("model") or "mock-model")
        completion_id = f"chatcmpl_{uuid4().hex}"
        created = int(time.time())
        calls: list[dict[str, Any]] = []
        emitted: list[dict[str, Any]] = []
        for name, args in tool_calls:
            call = {
                "id": f"call_{uuid4().hex}",
                "type": "function",
                "function": {"name": name, "arguments": json.dumps(args)},
            }
            if turn_id is None and _has_user_prompt(payload):
                _issue(_reply_text(payload), f"id:{call['id']}")
            calls.append(call)
            emitted.append({"call_id": call["id"], "name": name, "arguments": args})
        if not payload.get("stream", False):
            self._send_model_json(
                {
                    "id": completion_id,
                    "object": "chat.completion",
                    "created": created,
                    "model": model,
                    "choices": [
                        {
                            "index": 0,
                            "message": {
                                "role": "assistant",
                                "content": text,
                                "tool_calls": calls,
                            },
                            "finish_reason": "tool_calls",
                        }
                    ],
                    "usage": _openai_usage(usage),
                },
                turn_id,
            )
            return emitted
        chunk = {
            "id": completion_id,
            "object": "chat.completion.chunk",
            "created": created,
            "model": model,
        }
        frames: list[tuple] = [
            (
                None,
                {
                    **chunk,
                    "choices": [
                        {
                            "index": 0,
                            "delta": {"role": "assistant"},
                            "finish_reason": None,
                        }
                    ],
                },
            )
        ]
        if text is not None and _reasoning_on(pace):
            frames.extend(
                (
                    None,
                    {**chunk, "choices": [{"index": 0, "delta": {"reasoning_content": piece}, "finish_reason": None}]},
                    at,
                )
                for piece, at in reasoning_chunks(pace)
            )
        if text is not None:
            chunks = _text_chunks(text, pace)
            frames.extend(
                (
                    None,
                    {
                        **chunk,
                        "choices": [
                            {
                                "index": 0,
                                "delta": {"content": content},
                                "finish_reason": None,
                            }
                        ],
                    },
                    at,
                )
                for content, at in chunks
            )
        frames.append(
            (
                None,
                {
                    **chunk,
                    "choices": [
                        {
                            "index": 0,
                            "delta": {"tool_calls": [{"index": idx, **call} for idx, call in enumerate(calls)]},
                            "finish_reason": None,
                        }
                    ],
                },
            )
        )
        frames.extend(
            [
                (
                    None,
                    {
                        **chunk,
                        "choices": [{"index": 0, "delta": {}, "finish_reason": "tool_calls"}],
                    },
                ),
                (None, {**chunk, "choices": [], "usage": _openai_usage(usage)}),
                (None, "[DONE]"),
            ]
        )
        self._send_model_sse(frames, turn_id)
        return emitted

    def _gemini_payload(
        self,
        text: str | None,
        model: str,
        *,
        calls: tuple[tuple[str, dict], ...] = (),
    ) -> dict:
        parts: list[dict[str, Any]] = [{"text": text}] if text is not None else []
        for name, args in calls:
            parts.append({"functionCall": {"name": name, "args": args}})
        return {
            "candidates": [
                {
                    "content": {"role": "model", "parts": parts},
                    "finishReason": "STOP",
                    "index": 0,
                }
            ],
            "usageMetadata": {
                "promptTokenCount": INPUT_TOKENS,
                "candidatesTokenCount": OUTPUT_TOKENS,
                "totalTokenCount": TOTAL_TOKENS,
                "cachedContentTokenCount": 0,
                "thoughtsTokenCount": 0,
            },
            "modelVersion": model.removeprefix("models/"),
        }

    def _gemini(self, payload: dict, model: str, *, stream: bool) -> None:
        plan = self._generation_plan(payload)
        if self._answered_with_error(plan, "gemini"):
            return
        calls = plan.effective_tool_calls()
        kind = "tool" if calls else "text"
        print(
            f"POST gemini -> {kind} {','.join(c[0] for c in calls)}",
            flush=True,
        )
        emitted: list[dict[str, Any]] = []
        for name, args in calls:
            cid = f"gemini:{name}:{uuid4().hex}"
            if plan.turn_id is None and _has_user_prompt(payload):
                _issue(_reply_text(payload), cid)
            emitted.append({"call_id": cid, "name": name, "arguments": args})
        result = self._gemini_payload(plan.text, model, calls=calls)
        if stream and plan.pace is not None and plan.text is not None:
            chunks = _text_chunks(plan.text, plan.pace)
            frames = []
            if _reasoning_on(plan.pace):
                for piece, at in reasoning_chunks(plan.pace):
                    thought = self._gemini_payload(piece, model)
                    thought["candidates"][0]["content"]["parts"][0]["thought"] = True
                    del thought["candidates"][0]["finishReason"]
                    del thought["usageMetadata"]
                    frames.append((None, thought, at))
            for index, (chunk, at) in enumerate(chunks):
                last = index == len(chunks) - 1
                piece = self._gemini_payload(chunk, model, calls=calls if last else ())
                if not last:
                    del piece["candidates"][0]["finishReason"]
                    del piece["usageMetadata"]
                frames.append((None, piece, at))
            self._send_model_sse(frames, plan.turn_id)
        elif stream:
            self._send_model_sse([(None, result)], plan.turn_id)
        else:
            self._send_model_json(result, plan.turn_id)
        self._finish_plan(plan, payload, emitted)


class ThreadedServer(ThreadingHTTPServer):
    allow_reuse_address = True
    daemon_threads = True

    def __init__(
        self,
        server_address,
        request_handler_class,
        bind_and_activate: bool = True,
        *,
        script_turns: list[dict] | None = None,
        script_sha256: str | None = None,
        receipt_file: Path | None = None,
        stream_log: Path | None = None,
        log_all_frames: bool = False,
        dump_dir: Path | None = None,
        gate_dir: Path | None = None,
    ):
        super().__init__(server_address, request_handler_class, bind_and_activate)
        self.stream_log = stream_log
        self.dump_dir = dump_dir
        self.gate_dir = gate_dir
        if self.gate_dir is not None and self.gate_dir.is_dir():
            for existing_gate in self.gate_dir.glob("*.gate"):
                if existing_gate.is_file():
                    existing_gate.unlink(missing_ok=True)
        self.log_all_frames = log_all_frames  # also log unpaced frames (a tool call's arguments), for harnesses that time them
        self._stream_log_lock = threading.Lock()
        self.script_turns = script_turns or []
        self.script_sha256 = script_sha256
        self.receipt_file = receipt_file
        self.endpoint = f"http://{HOST}:{self.server_port}"
        self._requests: list[dict] = []
        self._ledger_turns: list[dict[str, Any]] = []
        self._gates: dict[str, threading.Event] = {}
        self._gate_events: list[dict[str, Any]] = []
        self._gate_lock = threading.Lock()
        self._receipt_lock = threading.Lock()
        self._write_receipt_locked()

    def _gate_event(self, name: str) -> threading.Event:
        with self._gate_lock:
            ev = self._gates.get(name)
            if ev is None:
                ev = threading.Event()
                self._gates[name] = ev
            return ev

    def _gate_marker_path(self, name: str) -> Path | None:
        if self.gate_dir is None:
            return None
        return self.gate_dir / f"{name}.gate"

    def open_gate(self, name: str) -> None:
        ev = self._gate_event(name)
        now = time.monotonic()
        with self._gate_lock:
            already = ev.is_set()
            ev.set()
            if not already:
                self._gate_events.append({"gate": name, "action": "open", "t": now})
            marker = self._gate_marker_path(name)
            if marker is not None and not marker.exists():
                marker.parent.mkdir(parents=True, exist_ok=True)
                tmp = marker.with_name(f".{marker.name}.{os.getpid()}.{threading.get_ident()}.tmp")
                tmp.write_text("open\n", encoding="ascii")
                os.replace(tmp, marker)

    def wait_gate(self, name: str, *, timeout_s: float = 30.0) -> None:
        ev = self._gate_event(name)
        deadline = time.monotonic() + timeout_s
        while not ev.is_set():
            marker = self._gate_marker_path(name)
            if marker is not None and marker.is_file():
                self.open_gate(name)
                break
            remaining = deadline - time.monotonic()
            if remaining <= 0:
                with self._gate_lock:
                    self._gate_events.append({"gate": name, "action": "timeout", "t": time.monotonic()})
                raise TimeoutError(f"scripted model timed out waiting on gate {name!r} after {timeout_s:.1f}s")
            ev.wait(timeout=min(0.05, remaining))
        with self._gate_lock:
            self._gate_events.append({"gate": name, "action": "passed", "t": time.monotonic()})

    def gates_status(self) -> dict[str, Any]:
        with self._gate_lock:
            return {
                "gates": {name: ev.is_set() for name, ev in sorted(self._gates.items())},
                "events": list(self._gate_events),
            }

    def record_ledger_turn(
        self,
        *,
        plan: GenerationPlan,
        payload: dict,
        emitted_calls: list[dict[str, Any]],
    ) -> None:
        all_text = "\n".join(_string_leaves({k: v for k, v in payload.items() if k != "tools"}))
        task_ids = sorted(set(re.findall(r"<task-id>\s*([^<\s]+)\s*</task-id>", all_text)))
        entry = {
            "t": time.monotonic(),
            "turn_id": plan.turn_id,
            "reply_preview": (plan.text or "")[:160] if plan.text is not None else None,
            "emitted_calls": emitted_calls,
            "observed_task_notification_ids": task_ids,
        }
        if expected := os.environ.get("TT_OBSERVE_TEXT"):
            # MCP server instructions can travel as a tool namespace description.
            entry["observed_text"] = expected in all_text or any(expected in text for text in _string_leaves(payload.get("tools")))
            entry["has_tools"] = bool(payload.get("tools"))
        with self._receipt_lock:
            self._ledger_turns.append(entry)

    def ledger(self) -> dict[str, Any]:
        with self._receipt_lock:
            turns = list(self._ledger_turns)
        return {
            "turns": turns,
            "gates": self.gates_status(),
        }

    def _receipt_locked(self) -> dict:
        return {
            "scripted_model": {
                "endpoint": self.endpoint,
                "script_sha256": self.script_sha256,
                "served_requests": sum(request["status"] == "served" for request in self._requests),
            },
            "requests": [dict(request) for request in self._requests],
        }

    def receipt(self) -> dict:
        with self._receipt_lock:
            return self._receipt_locked()

    def log_paced_frame(self, sent_at: float, encoded: str) -> None:
        """Append (time.monotonic() after the write, frame) for each paced frame, so a reader can time the model side."""
        if self.stream_log is None:
            return
        with self._stream_log_lock, self.stream_log.open("a", encoding="utf-8") as handle:
            handle.write(json.dumps({"t": sent_at, "frame": encoded}, separators=(",", ":")) + "\n")

    def begin_model_request(self, turn_id: str | None) -> int:
        with self._receipt_lock:
            request_id = len(self._requests) + 1
            self._requests.append({"request_id": request_id, "matched_turn_id": turn_id, "status": "pending"})
            self._write_receipt_locked()
            return request_id

    def mark_model_request_served(self, request_id: int, *, error: str | None = None) -> None:
        self._set_model_request_status(request_id, "served", error=error)

    def mark_model_request_failed(self, request_id: int) -> None:
        self._set_model_request_status(request_id, "failed")

    def _set_model_request_status(self, request_id: int, status: str, *, error: str | None = None) -> None:
        with self._receipt_lock:
            if request_id < 1 or request_id > len(self._requests):
                raise RuntimeError(f"unknown scripted model request id: {request_id}")
            request = self._requests[request_id - 1]
            if request["status"] == "failed":
                return
            request["status"] = status
            if error is not None:
                request["scripted_error"] = error
            self._write_receipt_locked()

    def _write_receipt_locked(self) -> None:
        if self.receipt_file is None:
            return
        self.receipt_file.parent.mkdir(parents=True, exist_ok=True)
        temporary = self.receipt_file.with_name(f".{self.receipt_file.name}.{os.getpid()}.tmp")
        temporary.write_text(
            json.dumps(self._receipt_locked(), separators=(",", ":")) + "\n",
            encoding="utf-8",
        )
        os.replace(temporary, self.receipt_file)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", type=int, default=0, help="listen port (0 chooses a free port)")
    parser.add_argument("--port-file", type=Path, help="write the bound port here after listening")
    parser.add_argument(
        "--script",
        type=Path,
        default=os.environ.get("LONGHOUSE_SCRIPTED_MODEL_SCRIPT") or None,
        help="ordered JSON scenario file (default: LONGHOUSE_SCRIPTED_MODEL_SCRIPT)",
    )
    parser.add_argument(
        "--receipt-file",
        type=Path,
        default=os.environ.get("LONGHOUSE_SCRIPTED_MODEL_RECEIPT") or None,
        help="write the current run receipt to this file",
    )
    parser.add_argument(
        "--stream-log",
        type=Path,
        default=os.environ.get("LONGHOUSE_SCRIPTED_MODEL_STREAM_LOG") or None,
        help="append one JSON line (monotonic send time, frame) per paced frame written",
    )
    parser.add_argument(
        "--stream-log-all",
        action="store_true",
        help="with --stream-log, also log frames that are not paced (tool calls)",
    )
    parser.add_argument("--dump-requests", type=Path, help="debugging: write every request body into this directory")
    parser.add_argument(
        "--gate-dir",
        type=Path,
        default=os.environ.get("LONGHOUSE_SCRIPTED_MODEL_GATE_DIR") or None,
        help="directory of synchronization gate files shared with scripted shell tools",
    )
    args = parser.parse_args()
    if not 0 <= args.port <= 65535:
        parser.error("--port must be between 0 and 65535")

    script_turns: list[dict] = []
    script_sha256 = None
    if args.script is not None:
        try:
            script_turns, script_sha256 = load_script(args.script)
        except (OSError, ValueError) as exc:
            parser.error(str(exc))

    server = ThreadedServer(
        (HOST, args.port),
        MockHandler,
        script_turns=script_turns,
        script_sha256=script_sha256,
        receipt_file=args.receipt_file,
        stream_log=args.stream_log,
        log_all_frames=args.stream_log_all,
        dump_dir=args.dump_requests,
        gate_dir=args.gate_dir,
    )
    if args.dump_requests:
        args.dump_requests.mkdir(parents=True, exist_ok=True)
    if args.port_file:
        # Atomic: a reader polling for the file must never see it empty.
        partial = args.port_file.with_name(args.port_file.name + ".partial")
        partial.write_text(f"{server.server_port}\n", encoding="ascii")
        partial.replace(args.port_file)
    print(f"Console mock LLM listening on {HOST}:{server.server_port}", flush=True)
    try:
        server.serve_forever(poll_interval=0.1)
    except KeyboardInterrupt:
        pass
    finally:
        server.server_close()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
