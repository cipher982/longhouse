"""Provider-neutral conversation-reset observations and deterministic oracles."""

from __future__ import annotations

import hashlib
import json
import sqlite3
import time
from collections.abc import Mapping
from contextlib import closing
from pathlib import Path
from typing import Any

from zerg.provider_contract.longhouse_paths import get_machine_state_path
from zerg.provider_contract.longhouse_paths import get_machine_token_path
from zerg.provider_contract.longhouse_paths import resolve_longhouse_home
from zerg.qa.live_kit import RuntimeHostError
from zerg.qa.live_kit import runtime_host_json


def marker_digest(value: str) -> str:
    return hashlib.sha256(value.encode("utf-8")).hexdigest()


def _shipper_database_path(shipper_db: Path | None) -> Path:
    if shipper_db is not None:
        return shipper_db.expanduser()
    return resolve_longhouse_home() / "agent" / "longhouse-shipper.db"


def longhouse_source_binding(
    provider: str,
    provider_session_id: str,
    *,
    shipper_db: Path | None = None,
) -> str | None:
    shipper_db = _shipper_database_path(shipper_db)
    if not shipper_db.is_file():
        return None
    try:
        with closing(sqlite3.connect(shipper_db)) as conn:
            row = conn.execute(
                """
                SELECT bound_session_id
                FROM source_epoch_registry
                WHERE provider = ? AND provider_session_id = ?
                ORDER BY updated_at DESC
                LIMIT 1
                """,
                (provider, provider_session_id),
            ).fetchone()
    except sqlite3.Error:
        return None
    return str(row[0]).strip() if row and row[0] else None


def longhouse_provider_aliases(
    provider: str,
    session_id: str,
    *,
    shipper_db: Path | None = None,
) -> tuple[str, ...]:
    """Return provider identities durably bound to one local Longhouse session."""

    shipper_db = _shipper_database_path(shipper_db)
    if not shipper_db.is_file():
        return ()
    try:
        with closing(sqlite3.connect(shipper_db)) as conn:
            rows = conn.execute(
                """
                SELECT provider_session_id
                FROM source_epoch_registry
                WHERE provider = ?
                  AND bound_session_id = ?
                  AND provider_session_id IS NOT NULL
                  AND provider_session_id != ''
                ORDER BY created_at, source_epoch
                """,
                (provider, session_id),
            ).fetchall()
    except sqlite3.Error:
        return ()
    return tuple(dict.fromkeys(str(row[0]).strip() for row in rows if row and str(row[0]).strip()))


def tail_sequence(payload: Mapping[str, Any], marker_a: str, reset_command: str, marker_b: str) -> dict[str, Any]:
    """Measure marker/reset order from individual archived events.

    Event-by-event matching avoids accidental ordering from JSON object metadata.
    """

    events = payload.get("events")
    rows = events if isinstance(events, list) else []
    rendered = [json.dumps(row, ensure_ascii=False, sort_keys=True) for row in rows]

    def first(value: str, *, after: int = -1) -> int:
        return next((index for index, row in enumerate(rendered) if index > after and value in row), -1)

    marker_a_index = first(marker_a)
    reset_index = next(
        (
            index
            for index, row in enumerate(rows)
            if index > marker_a_index
            and (
                reset_command in rendered[index]
                or (
                    isinstance(row, Mapping)
                    and row.get("role") == "system"
                    and "Conversation reset" in (row.get("content"), row.get("content_text"))
                )
            )
        ),
        -1,
    )
    marker_b_index = first(marker_b, after=max(marker_a_index, reset_index))
    ordered = 0 <= marker_a_index < reset_index < marker_b_index
    return {
        "pre_reset_raw_preserved": marker_a_index >= 0,
        "post_reset_raw_preserved": marker_b_index >= 0,
        "reset_boundary_observable": reset_index >= 0,
        "tail_marker_order": [marker_digest(marker_a), "reset", marker_digest(marker_b)] if ordered else [],
        "event_indices": {
            "marker_a": marker_a_index,
            "reset": reset_index,
            "marker_b": marker_b_index,
        },
    }


def _enrolled_runtime_host() -> tuple[str, str]:
    """The Runtime Host this machine is signed in to, and its device token."""

    try:
        url = str(json.loads(get_machine_state_path().read_text(encoding="utf-8")).get("runtime_url") or "").strip()
        token = get_machine_token_path().read_text(encoding="utf-8").strip()
    except (OSError, json.JSONDecodeError) as exc:
        raise RuntimeError(f"this machine is not signed in to a Runtime Host: {exc}") from exc
    if not url or not token:
        raise RuntimeError("this machine is not signed in to a Runtime Host")
    return url, token


def observe_longhouse_tail(session_id: str, marker_a: str, marker_b: str, *, timeout: float) -> dict[str, Any]:
    """The served session once it shows both markers, or the last answer before the deadline."""

    api_url, token = _enrolled_runtime_host()
    deadline = time.monotonic() + timeout
    last: dict[str, Any] = {}
    while time.monotonic() < deadline:
        try:
            last = runtime_host_json(api_url, token, f"sessions/{session_id}/tail?limit=100&roles=user,assistant,system")
        except RuntimeHostError as exc:
            # Only "not served yet" is worth waiting for; a refused token or route never gets better.
            if exc.status != 404 and exc.status < 500:
                raise
        except OSError:
            pass
        raw = json.dumps(last, ensure_ascii=False)
        if marker_a in raw and marker_b in raw:
            break
        time.sleep(1.0)
    return last


def execution_summary(observation: Mapping[str, Any] | None, *, observation_path: Path, terminal_path: Path) -> dict[str, Any]:
    evaluation = evaluate_reset_observation(observation) if observation else None
    return {
        "status": "completed" if observation else "failed",
        "execution_status": "completed" if observation else "failed",
        "semantic_status": evaluation.get("status") if evaluation else "not_evaluated",
        "failed_assertions": evaluation.get("failed_assertions", []) if evaluation else [],
        "observation_path": str(observation_path),
        "terminal_path": str(terminal_path),
    }


def observation_exit_code(observation: Mapping[str, Any]) -> int:
    """Make direct canary targets fail when their semantic assertions fail."""

    return 0 if evaluate_reset_observation(observation)["status"] == "pass" else 1


def classify_identity_transition(before: str | None, after: str | None) -> str:
    if not before or not after:
        return "unobserved"
    return "reused" if before == after else "rotated"


def evaluate_reset_observation(observation: Mapping[str, Any]) -> dict[str, Any]:
    before = observation.get("before") if isinstance(observation.get("before"), Mapping) else {}
    after = observation.get("after") if isinstance(observation.get("after"), Mapping) else {}
    provider = observation.get("provider_transition") if isinstance(observation.get("provider_transition"), Mapping) else {}
    archive = observation.get("archive") if isinstance(observation.get("archive"), Mapping) else {}
    longhouse = observation.get("longhouse") if isinstance(observation.get("longhouse"), Mapping) else {}
    observed_transition = classify_identity_transition(
        _optional_text(before.get("provider_session_id")),
        _optional_text(after.get("provider_session_id")),
    )
    declared_transition = str(observation.get("identity_transition") or observed_transition)
    transition_consistent = declared_transition == observed_transition
    process_before = _optional_text(before.get("provider_process_id"))
    process_after = _optional_text(after.get("provider_process_id"))
    assertions = {
        "reset_command_accepted_quiescent": observation.get("reset_command_accepted") is True,
        "provider_identity_transition_observed": observed_transition in {"rotated", "reused"} and transition_consistent,
        "pre_reset_history_retained": provider.get("pre_reset_history_retained") is True,
        "post_reset_turn_bound_to_active_identity": provider.get("post_reset_turn_bound_to_active_identity") is True,
        "pre_reset_messages_not_copied_to_new_history": provider.get("pre_reset_messages_not_copied") is True,
        "reset_kept_cli_invocation": bool(process_before and process_after and process_before == process_after),
        "pre_reset_raw_preserved": archive.get("pre_reset_raw_preserved") is True,
        "post_reset_raw_preserved": archive.get("post_reset_raw_preserved") is True,
        "reset_boundary_observable": archive.get("reset_boundary_observable") is True,
        "tail_order_conserved": _tail_order_conserved(archive.get("tail_marker_order")),
        "source_identity_preserved": archive.get("source_identity_preserved") is True,
        "longhouse_alias_targets_active_identity": bool(
            _optional_text(after.get("provider_session_id"))
            and _optional_text(after.get("provider_session_id")) in (longhouse.get("provider_alias_ids") or [])
            and longhouse.get("provider_alias_matches_after") is True
        ),
    }
    if "source_binding_matches" in longhouse:
        assertions["longhouse_source_bound_to_managed_session"] = longhouse.get("source_binding_matches") is True
    failed = sorted(name for name, passed in assertions.items() if not passed)
    return {
        "status": "pass" if not failed else "fail",
        "failure_code": None if not failed else "conversation_reset_assertion_failed",
        "assertions": assertions,
        "failed_assertions": failed,
        "observed_identity_transition": observed_transition,
        "declared_identity_transition": declared_transition,
    }


def _optional_text(value: Any) -> str | None:
    text = str(value or "").strip()
    return text or None


def _tail_order_conserved(value: Any) -> bool:
    if not isinstance(value, list) or len(value) != 3:
        return False
    return bool(value[0] and value[1] == "reset" and value[2] and value[0] != value[2])
