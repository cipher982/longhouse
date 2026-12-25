#!/usr/bin/env python3
"""Live provider-release proof for the complete Console control path.

The producer deliberately enters through the Runtime Host HTTP API.  A
disposable real Machine Agent receives ``session.turn.start`` over its normal
control WebSocket and launches the exact staged stock provider binary.  The
proof then joins the local adapter claim to the Runtime Host's durable
assistant event, exercises the provider's typed interrupt contract, and
checks exact-process cleanup.
"""

from __future__ import annotations

import hashlib
import json
import re
import time
import urllib.error
import urllib.request
from collections.abc import Mapping
from pathlib import Path
from typing import Any

from zerg.qa.answer_markers import marker_answer_count
from zerg.qa.console_served_state_core import NATIVE_TRANSCRIPT_EMPTY
from zerg.qa.console_served_state_core import NATIVE_TRANSCRIPT_MID_WRITE
from zerg.qa.console_served_state_core import NATIVE_TRANSCRIPT_READ
from zerg.qa.console_served_state_core import NATIVE_TRANSCRIPT_UNREADABLE
from zerg.qa.console_served_state_core import native_transcript_state
from zerg.qa.live_session_toolkit import write_json
from zerg.qa.pi_native import pi_transcript_rows


def _sha256_bytes(value: bytes) -> str:
    return f"sha256:{hashlib.sha256(value).hexdigest()}"


def _sha256_file(path: Path) -> str:
    return _sha256_bytes(path.read_bytes())


def _request(
    api_url: str,
    token: str,
    method: str,
    path: str,
    payload: Mapping[str, object] | None = None,
    *,
    timeout: float = 30,
) -> dict[str, Any]:
    body = json.dumps(dict(payload)).encode() if payload is not None else None
    request = urllib.request.Request(
        f"{api_url.rstrip('/')}{path}",
        data=body,
        method=method,
        headers={
            "X-Agents-Token": token,
            "Content-Type": "application/json",
            "User-Agent": "LonghouseProviderConsoleLifecycle/1.0",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:
            value = json.loads(response.read())
    except urllib.error.HTTPError as exc:
        detail = exc.read().decode("utf-8", "replace")[:1000]
        raise RuntimeError(f"{method} {path} returned HTTP {exc.code}: {detail}") from exc
    if not isinstance(value, dict):
        raise RuntimeError(f"{method} {path} returned a non-object response")
    return value


def _native_assistant_rows(provider: str, path: Path) -> tuple[list[dict[str, object]] | None, str, list[str]]:
    """The assistant rows of the provider's own record at ``path``, what the read found, and the sessions it names.

    Each row has the ``id`` the provider gave it (None when it gave none), its
    ``source_offset`` and, where the reader knows it, ``source_end`` in the
    record, and a ``text`` that keeps one line group per text block.

    What the read found is one of the states of `native_transcript_state`. A
    record that could not be read, or is empty, has no rows to give (None). A
    record that ends inside a row gives the complete rows before that last
    line and says ``mid_write``: the row still being written must not hide the
    ones already there, and a reader that needs the whole record (how many
    rows answer, for a served page to be held to) can see that it has not got
    it.
    """

    if provider == "pi":
        parsed, provider_session_id, metadata = pi_transcript_rows(path)
        if metadata.get("error"):
            return None, NATIVE_TRANSCRIPT_UNREADABLE, []
        if not metadata.get("source_end_offset") or not metadata.get("lines"):
            return None, NATIVE_TRANSCRIPT_EMPTY, []
        state = NATIVE_TRANSCRIPT_READ if metadata.get("complete_last_line") is True else NATIVE_TRANSCRIPT_MID_WRITE
        complete_end = int(metadata.get("complete_end_offset") or 0)
        rows = [
            {
                "id": row.get("entry_id"),
                "source_offset": int(row.get("source_offset") or 0),
                "source_end": None,
                "text": str(row.get("text") or ""),
            }
            for row in parsed
            if row.get("type") == "assistant" and int(row.get("source_offset") or 0) < complete_end
        ]
        sessions = [provider_session_id] if isinstance(provider_session_id, str) and provider_session_id else []
    else:
        try:
            content: bytes | None = path.read_bytes()
        except OSError:
            content = None
        state = native_transcript_state(content)
        if content is None or state not in {NATIVE_TRANSCRIPT_READ, NATIVE_TRANSCRIPT_MID_WRITE}:
            return None, state, []
        rows = []
        sessions = []
        source_offset = 0
        # Up to the last newline: a line without one is a row still being written.
        for raw_line in content[: content.rfind(b"\n") + 1].splitlines(keepends=True):
            line_end = source_offset + len(raw_line)
            try:
                event = json.loads(raw_line) if raw_line.strip() else None
            except json.JSONDecodeError:
                event = None
            if isinstance(event, Mapping):
                message = event.get("message")
                assistant = isinstance(message, Mapping) and message.get("role") == "assistant"
                if provider == "omp":
                    if event.get("type") == "session" and isinstance(event.get("id"), str) and event["id"]:
                        sessions.append(event["id"])
                    if assistant and event.get("type") in {"message", "message_end"}:
                        rows.append(
                            {
                                "id": event.get("id"),
                                "source_offset": source_offset,
                                "source_end": line_end,
                                "text": _native_message_text(message),
                            }
                        )
                elif provider == "claude" and assistant and event.get("type") == "assistant":
                    rows.append(
                        {
                            "id": event.get("uuid"),
                            "source_offset": source_offset,
                            "source_end": line_end,
                            "text": _native_message_text(message),
                        }
                    )
            source_offset = line_end
    return rows, state, sessions


def _native_answer_rows(
    provider: str, path: Path, marker: str, *, alongside: tuple[str, ...] = (), recalled: bool = False
) -> tuple[dict[str, int] | None, str]:
    """The provider's own rows at ``path`` that answer ``marker``, by id, and what the read found.

    The one reader a served page is held to, for a Console turn and for a Helm
    session alike. Each answering row's id maps to how often it answers
    (``zerg.qa.answer_markers``; for ``recalled``, how often it holds the
    phrase). The rows are None unless the record was read to the end: one that
    could not be read, is empty or ends inside a row is not a record without
    answers, it is one whose answers are not known yet. They are None too when
    a row that answers has no id: a reply that cannot be named cannot be held
    to anything by id, and that is not the same as the provider not replying.
    """

    rows, state, _sessions = _native_assistant_rows(provider, path)
    if rows is None or state != NATIVE_TRANSCRIPT_READ:
        return None, state
    answers: dict[str, int] = {}
    for row in rows:
        text = str(row["text"])
        count = text.count(marker) if recalled else marker_answer_count(text, marker, alongside=alongside)
        if not count:
            continue
        if not isinstance(row["id"], str) or not row["id"]:
            return None, NATIVE_TRANSCRIPT_UNREADABLE
        # OMP can retain a message more than once while it reconciles its
        # stream; the record that answers most is the row as it stands.
        answers[row["id"]] = max(answers.get(row["id"], 0), count)
    return answers, state


def _native_message_text(message: Mapping[str, object], kinds: frozenset[str] = frozenset({"text"})) -> str:
    """Text of a native message, one line group per text block.

    Blocks are joined with a newline: the Runtime Host serves each text block
    as its own event, and a marker that ends one block must not run into the
    first word of the next.
    """

    content = message.get("content")
    if isinstance(content, str):
        return content
    if not isinstance(content, list):
        return ""
    return "\n".join(
        str(block["text"])
        for block in content
        if isinstance(block, Mapping) and block.get("type") in kinds and isinstance(block.get("text"), str)
    )


def _served_run_terminal_evidence(
    api_url: str,
    token: str,
    session_id: str,
    run_id: str,
    *,
    timeout: float = 30,
) -> dict[str, object]:
    """Read canonical terminal facts for one exact served run."""

    try:
        diagnostic = _request(api_url, token, "GET", f"/api/agents/sessions/{session_id}/state-diagnostics", timeout=timeout)
    except Exception as exc:  # noqa: BLE001 - cleanup evidence must fail closed
        return {
            "retired": False,
            "session_id": session_id,
            "expected_run_id": run_id,
            "error": f"{type(exc).__name__}: {exc}",
        }
    shadow = diagnostic.get("shadow") if isinstance(diagnostic.get("shadow"), Mapping) else {}
    run = shadow.get("run") if isinstance(shadow, Mapping) and isinstance(shadow.get("run"), Mapping) else {}
    activity = shadow.get("activity") if isinstance(shadow, Mapping) and isinstance(shadow.get("activity"), Mapping) else {}
    terminal_state = str(run.get("lifecycle") or run.get("state") or "").lower()
    activity_state = str(activity.get("state") or "").lower()
    served_session_id = str(diagnostic.get("session_id") or "")
    served_run_id = str(run.get("id") or "")
    session_identity_match = served_session_id == session_id
    run_identity_match = bool(run_id) and served_run_id == run_id
    activity_compatible = activity_state in {"", "unknown", "quiescent", "idle", "finished"}
    retired = (
        diagnostic.get("served_path") == "canonical_session_detail"
        and session_identity_match
        and run_identity_match
        and terminal_state in {"completed", "ended", "failed", "cancelled", "terminal", "stopped"}
        and activity_compatible
    )
    return {
        "retired": retired,
        "session_id": session_id,
        "served_session_id": served_session_id,
        "expected_run_id": run_id or None,
        "served_run_id": served_run_id or None,
        "session_identity_match": session_identity_match,
        "run_identity_match": run_identity_match,
        "served_path": diagnostic.get("served_path"),
        "terminal_state": terminal_state or None,
        "activity_state": activity_state or None,
        "activity_state_authority": "diagnostic_head" if activity_state else "terminal_run_facts",
    }


def _served_run_inventory_evidence(
    api_url: str,
    token: str,
    session_id: str,
    claims: list[dict[str, Any]],
) -> dict[str, object]:
    """Prove the served run inventory retired the provider execution owner."""

    terminal_claims = [claim for claim in claims if claim.get("state") == "terminal"]
    claim_session_ids = [str(claim.get("session_id") or "").strip() for claim in claims]
    claim_run_ids = [str(claim.get("run_id") or "").strip() for claim in claims]
    expected_run_id = claim_run_ids[-1] if claim_run_ids and claim_run_ids[-1] else None
    terminal_evidence = _served_run_terminal_evidence(api_url, token, session_id, expected_run_id or "")
    terminal_state = str(terminal_evidence.get("terminal_state") or "")
    activity_state = str(terminal_evidence.get("activity_state") or "")
    served_session_id = str(terminal_evidence.get("served_session_id") or "")
    served_run_id = str(terminal_evidence.get("served_run_id") or "")
    session_identity_match = terminal_evidence.get("session_identity_match") is True
    run_identity_match = terminal_evidence.get("run_identity_match") is True
    terminal_run_proven = (
        len(terminal_claims) == len(claims)
        and bool(claims)
        and all(session_id == claim_session_id for claim_session_id in claim_session_ids)
        and len(claim_run_ids) == len(claims)
        and all(claim_run_ids)
        and terminal_evidence.get("served_path") == "canonical_session_detail"
        and session_identity_match
        and run_identity_match
        and terminal_state in {"completed", "ended", "failed", "cancelled", "terminal", "stopped"}
        and terminal_evidence.get("retired") is True
    )
    # Activity heads are expiring observations. A missing/unknown head must
    # not be converted into idle; terminal claim/run facts prove retirement
    # here, while an explicitly active head still disproves it.
    activity_compatible = activity_state in {"", "unknown", "quiescent", "idle", "finished"}
    retired = terminal_run_proven and activity_compatible
    return {
        "retired": retired,
        "active_run_count": 0 if retired else None,
        "session_id": session_id,
        "served_session_id": served_session_id,
        "expected_run_id": expected_run_id,
        "served_run_id": served_run_id or None,
        "session_identity_match": session_identity_match,
        "run_identity_match": run_identity_match,
        "served_path": terminal_evidence.get("served_path"),
        "terminal_state": terminal_state or None,
        "activity_state": activity_state or None,
        "activity_state_authority": "diagnostic_head" if activity_state else "terminal_run_facts",
        "run_ids": claim_run_ids,
        "terminal_evidence": terminal_evidence,
        **({"error": terminal_evidence["error"]} if terminal_evidence.get("error") else {}),
    }


def _wait_served_run_retirement(
    api_url: str,
    token: str,
    session_id: str,
    claims: list[dict[str, Any]],
    *,
    timeout: float = 30,
) -> dict[str, object]:
    """Wait for the terminal run fact to reach the served projection."""

    deadline = time.monotonic() + timeout
    attempts = 0
    last = _served_run_inventory_evidence(api_url, token, session_id, claims)
    while last.get("retired") is not True and time.monotonic() < deadline:
        attempts += 1
        time.sleep(0.5)
        last = _served_run_inventory_evidence(api_url, token, session_id, claims)
    last["retirement_wait_attempts"] = attempts
    last["retirement_wait_status"] = "pass" if last.get("retired") is True else "fail"
    return last


def _session_persistence_notices(content: bytes) -> list[dict[str, object]]:
    """OMP's own warnings, in one turn's output, about the session file it was started on.

    OMP raises ``{"type": "notice", "source": "session-persistence"}`` when
    another process still holds that file open, and names the file: a session
    about to continue somewhere else.
    """

    notices: list[dict[str, object]] = []
    for line in content.splitlines():
        if b"session-persistence" not in line:
            continue
        try:
            event = json.loads(line)
        except ValueError:
            continue
        if isinstance(event, Mapping) and event.get("type") == "notice" and event.get("source") == "session-persistence":
            message = str(event.get("message") or "")
            named = re.search(r"\S+\.jsonl", message)
            notices.append({"level": event.get("level"), "session_file": named.group(0) if named else None, "message": message[:500]})
    return notices


def _retain_claim_sources(
    root: Path,
    claims: list[dict[str, Any]],
    environment: Mapping[str, str],
    *,
    complete: bool = False,
) -> list[dict[str, object]]:
    """Verify retained provider bytes before the isolated HOME can disappear.

    The receipt also lists every session-persistence notice in the turns'
    output with the run that raised it, so a forked session is in the
    evidence of the first turn that saw it, whatever the run goes on to do.
    """

    secrets = [value for name, value in environment.items() if value and (name.endswith("_KEY") or name.endswith("_TOKEN"))]
    target_root = root / "provider-sources"
    retained: list[dict[str, object]] = []
    notices: list[dict[str, object]] = []
    seen: dict[tuple[str, str], list[dict[str, object]]] = {}
    for index, claim in enumerate(claims):
        run_id = str(claim.get("run_id") or index)
        identity = {
            name: claim.get(name) for name in ("provider", "session_id", "thread_id", "run_id", "provider_thread_id", "native_session_id")
        }
        for field in ("source_path", "stdout_path"):
            raw_path = claim.get(field)
            if not isinstance(raw_path, str) or not raw_path:
                continue
            key = (raw_path, field)
            if key in seen:
                seen[key].append(identity)
                continue
            identities = [identity]
            seen[key] = identities
            entry: dict[str, object] = {"source": raw_path, "kind": field, "identities": identities, "retained": False}
            source = Path(raw_path)
            try:
                content = source.read_bytes()
                original_digest = _sha256_bytes(content)
                for secret in secrets:
                    content = content.replace(secret.encode(), b"[REDACTED]")
                if field == "stdout_path":
                    notices += [
                        {"turn_index": index, "run_id": claim.get("run_id"), **found} for found in _session_persistence_notices(content)
                    ]
                max_bytes = 16 * 1024 * 1024
                truncated = not complete and len(content) > max_bytes
                if truncated:
                    content = content[:max_bytes] + b"\n[truncated by QA evidence bound]\n"
                expected_digest = _sha256_bytes(content)
                target = target_root / f"{index}-{run_id}-{field}.raw"
                target_root.mkdir(mode=0o700, parents=True, exist_ok=True)
                target.write_bytes(content)
                retained_digest = _sha256_file(target)
                verified = retained_digest == expected_digest and _sha256_file(source) == original_digest
                entry.update(
                    {
                        "path": target.relative_to(root).as_posix(),
                        "retained": verified,
                        "complete": not truncated,
                        "truncated": truncated,
                        "bytes": len(content),
                        "original_sha256": original_digest,
                        "retained_sha256": retained_digest,
                    }
                )
                if not verified:
                    entry["error"] = "source changed during retention or retained bytes failed verification"
            except OSError as exc:
                entry["error"] = f"{type(exc).__name__}: {exc}"
            retained.append(entry)
    write_json(root / "provider-source-retention.json", {"sources": retained, "session_persistence_notices": notices})
    return retained
