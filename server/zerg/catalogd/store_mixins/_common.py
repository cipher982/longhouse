"""Shared primitives, constants, and transaction helpers for CatalogStore."""

from __future__ import annotations

import json
import logging
import math
import os
import time
from collections.abc import Mapping
from contextlib import contextmanager
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from uuid import UUID

from sqlalchemy import Engine
from sqlalchemy import and_
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy.orm import Session

from zerg.catalogd.models import StorageSession
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveUser

# Log a stage breakdown when one write crosses this. Matched to the hosted hot
# API p95 budget (speed-of-light-database.md) so the log names writes that can
# push a caller past it, rather than narrating ordinary work.
_STAGE_TIMER_SLOW_MS = float(os.getenv("CATALOGD_STAGE_SLOW_MS", "250"))

DEVICE_TOKEN_LIMIT_PER_OWNER = 1_000

SESSION_READ_LIMIT = 100

# search-v2 claims newest sessions first. Sorting every eligible row costs
# ~86 ms per claim at a 40k-session rebuild backlog, held in the single writer;
# walking sessions by ix_sessions_last_activity_at stops at the first eligible
# rows (0.2 ms) but steps over every completed newer session. Walk when the
# backlog is large, sort when it is small (steady state, idle polls).
SEARCH_CLAIM_WALK_BACKLOG = 2_000

# Everything newer than the first row a walk could claim was completed, leased
# or waiting on retry, so the next walk starts there instead of re-stepping
# over the finished head of a rebuild (which made the walk O(completed) per
# claim, ~19k steps and catalogd at 100% midway through a 40k rebuild). New
# activity above the floor, expired leases and retries wait at most this long.
SEARCH_CLAIM_WALK_RESTART_SECONDS = 30.0

MACHINE_ENROLLMENT_LIMIT = 1_000

# Sources one source-resume request may ask about.
SOURCE_RESUME_MAX_SOURCES = 64

MACHINE_HEALTH_LIMIT = 100

# The capability projector consumes only its highest-ranked connection.  The
# ordering below is deliberately identical to that projector, so returning the
# winner preserves semantics while keeping a 100-row page bounded.
SESSION_CONNECTION_LIMIT = 1

SHADOW_STATE_HEALTH_SAMPLE_LIMIT = 100

SHADOW_STATE_HEALTH_WINDOW = timedelta(minutes=15)

_CONTROL_LEASE_TTL = timedelta(minutes=15)

# How long a dispatched Console turn counts as in flight for page admission
# once its own state stops being touched. Matches the control lease horizon:
# a turn nobody has advanced in fifteen minutes is not current work, and
# `live_console_turns` keeps such rows forever.
_CONSOLE_TURN_FRESHNESS = timedelta(minutes=15)

_TRUTHY_ENV = frozenset({"1", "true", "yes", "on"})

_MACHINE_HEALTH_HEARTBEAT_FIELDS = frozenset(
    {
        "device_id",
        "received_at",
        "version",
        "last_ship_at",
        "last_ship_attempt_at",
        "last_ship_result",
        "last_ship_latency_ms",
        "last_ship_http_status",
        "spool_pending",
        "spool_dead",
        "parse_errors_1h",
        "ship_attempts_1h",
        "ship_successes_1h",
        "ship_rate_limited_1h",
        "ship_server_errors_1h",
        "ship_payload_rejections_1h",
        "ship_payload_too_large_1h",
        "ship_retryable_client_errors_1h",
        "ship_connect_errors_1h",
        "ship_latency_p50_ms_1h",
        "ship_latency_p95_ms_1h",
        "disk_free_bytes",
        "is_offline",
    }
)

_MACHINE_HEALTH_RAW_FIELDS = frozenset(
    {
        "archive_backlog",
        "history_import",
        "resource_usage",
        "last_ship_error_kind",
        "last_ship_error_message",
        "ship_attempts_10m",
        "ship_successes_10m",
        "ship_rate_limited_10m",
        "ship_server_errors_10m",
        "ship_retryable_client_errors_10m",
        "ship_connect_errors_10m",
        "shipping_progress",
        "storage_v2_outbox",
        "runtime_event_outbox",
        "managed_launch_recovery",
        "update",
    }
)

# This JSON string is encoded again inside the RPC response. A 32 KiB inner
# cap leaves deterministic headroom below the 8 MiB frame even when all 100
# rows contain escape-heavy content that doubles during outer JSON encoding.
_MACHINE_HEALTH_RAW_MAX_BYTES = 32 * 1024

_MACHINE_HEALTH_QUERY_FIELDS = _MACHINE_HEALTH_HEARTBEAT_FIELDS | frozenset({"raw_json"})

SEMANTIC_PROJECTOR_ID = "semantic-v2"

KNOWN_PROJECTORS = (SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID)


def storage_projectors_for_provider(provider: str | None) -> tuple[str, ...]:
    """Return only the derived ledgers that can do work for one provider.

    Semantic-v2 exists solely to replay Claude's sequence-dependent native
    controls.  Registering it for every provider turned a few dozen real
    Claude repairs into a 27k-row no-op backlog after restart, delaying the
    human title debt the projector was introduced to repair.
    """

    downstream = ("search-v2", EMBEDDING_PROJECTOR_ID)
    return (SEMANTIC_PROJECTOR_ID, *downstream) if str(provider or "").strip().lower() == "claude" else downstream


# Projector rows are only ever created for these names. Anything else in
# projector_state is a retired generation: EMBEDDING_PROJECTOR_ID carries the
# embedding revision and a partition suffix, so bumping either renames the
# projector and strands every row under the old name where no worker will ever
# poll them again. Those rows are derived and disposable; reap them.
ACTIVE_PROJECTORS = ("render-v2", SEMANTIC_PROJECTOR_ID, "search-v2", EMBEDDING_PROJECTOR_ID)

# A search-v2 pass rebuilds the whole session's membership and recent-text rows,
# so its disk cost scales with session length, not with what changed. Measured on
# david010 (2026-12-05): a 1,366-object session was republished every ~13 s at
# ~5.5 MB of WAL per pass, and search writes were 84% of the tenant's ~6 MiB/s,
# amplified ~12x again by btrfs metadata. After a completed pass, a session waits
# this long before it can be claimed again; revisions that arrive meanwhile
# coalesce into the next pass (desired_revision only advances). The first pass of
# a session is never delayed, deletes and replacements reset retry_at, and no
# spec promises sub-minute search freshness. 60 s cuts a hot session's passes ~4.6x.
SEARCH_REPROJECT_SETTLE = timedelta(seconds=60)

# storage.session.read.v2 `scope`: what the caller reads after the session row.
STORAGE_SESSION_READ_SCOPES = frozenset({"page", "header", "session"})


def _delegation_payload(fact: Mapping[str, Any]) -> dict[str, Any] | None:
    payload = fact.get("payload")
    if isinstance(payload, Mapping):
        return dict(payload)
    try:
        decoded = json.loads(str(payload))
    except (TypeError, ValueError, json.JSONDecodeError):
        return None
    return decoded if isinstance(decoded, dict) else None


def _launch_attempt_is_unexpired(observed_at: datetime) -> Any:
    """SQL predicate: launch attempt is still within its expiry horizon.

    Rows with an explicit ``expires_at`` expire at that timestamp. Legacy or
    malformed rows with ``expires_at IS NULL`` are bounded by
    ``_CONTROL_LEASE_TTL`` from ``created_at`` so they can never block Console
    admission or hold live ownership forever.
    """

    fallback_floor = observed_at - _CONTROL_LEASE_TTL
    return or_(
        LiveSessionLaunchAttempt.expires_at > observed_at,
        and_(
            LiveSessionLaunchAttempt.expires_at.is_(None),
            LiveSessionLaunchAttempt.created_at > fallback_floor,
        ),
    )


def _open_run_holds_live_ownership(orm: Session, *, run: LiveSessionRun, observed_at: datetime) -> bool:
    """Whether an unended run still owns its provider thread right now.

    `ended_at IS NULL` alone is not ownership. A wrapper killed before it could
    ship its terminal fact (closed terminal, SIGKILL, machine sleep) leaves a
    run row that nothing ever reconciles, and the run is then indistinguishable
    from a live one to any reader that only looks at the column. The product's
    own horizon is the control lease (`_CONTROL_LEASE_TTL`, the same one
    `get_live_control_grant` fails closed on): a run whose attachment the machine
    has not stamped inside that window -- and which has published no runtime
    signal, asserted or otherwise, inside it -- is an orphan, not a second
    execution owner. Registration in flight is the remaining case that must still
    win: a pending, unexpired launch attempt is a resume that has not reported
    yet.

    The attachment's *state* does not decide this. A `detached` connection with a
    current stamp is a wrapper still reporting on this thread (the channel is
    only whether Longhouse holds the leash), while `attached` with a stale stamp
    is a process that stopped talking. Freshness is the signal; state is not.
    """

    lease_floor = observed_at - _CONTROL_LEASE_TTL
    live_control = (
        orm.query(LiveSessionConnection.id)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.released_at.is_(None),
            LiveSessionConnection.state.in_(("attached", "detached", "degraded")),
            LiveSessionConnection.last_health_at.is_not(None),
            LiveSessionConnection.last_health_at > lease_floor,
        )
        .first()
    )
    if live_control is not None:
        return True
    observed_utc = observed_at.astimezone(UTC).replace(tzinfo=None) if observed_at.tzinfo is not None else observed_at
    lease_floor_utc = lease_floor.astimezone(UTC).replace(tzinfo=None) if lease_floor.tzinfo is not None else lease_floor
    terminal_runtime = (
        orm.query(LiveRuntimeState.runtime_key)
        .filter(
            LiveRuntimeState.run_id == str(run.id),
            LiveRuntimeState.terminal_state.is_not(None),
        )
        .first()
    )
    if terminal_runtime is None:
        fresh_typed_state = (
            orm.query(LiveSessionState.session_id)
            .join(LiveSessionThread, LiveSessionThread.session_id == LiveSessionState.session_id)
            .filter(
                LiveSessionThread.id == str(run.thread_id),
                LiveSessionState.activity_run_id == str(run.id),
                or_(
                    LiveSessionState.activity_valid_until > observed_utc,
                    LiveSessionState.activity_observed_at > lease_floor_utc,
                    LiveSessionState.activity_received_at > lease_floor_utc,
                    LiveSessionState.activity_asserted_at > lease_floor_utc,
                ),
            )
            .first()
        )
        if fresh_typed_state is not None:
            return True
    fresh_signal = (
        orm.query(LiveRuntimeState.runtime_key)
        .filter(
            LiveRuntimeState.run_id == str(run.id),
            LiveRuntimeState.terminal_state.is_(None),
            or_(
                LiveRuntimeState.freshness_expires_at > observed_at,
                LiveRuntimeState.last_runtime_signal_at > lease_floor,
                LiveRuntimeState.last_asserted_at > lease_floor,
                LiveRuntimeState.updated_at > lease_floor,
            ),
        )
        .first()
    )
    if fresh_signal is not None:
        return True
    pending_attempt = (
        orm.query(LiveSessionLaunchAttempt.id)
        .filter(
            LiveSessionLaunchAttempt.run_id == str(run.id),
            LiveSessionLaunchAttempt.state == "pending",
            _launch_attempt_is_unexpired(observed_at),
        )
        .first()
    )
    return pending_attempt is not None


def _retire_orphaned_open_run(orm: Session, *, run: LiveSessionRun, observed_at: datetime) -> None:
    """End an unended run whose execution owner stopped reporting.

    Mirrors the terminal-evidence path (`_apply_exact_run_terminal_evidence`):
    the run ends and its control attachments close, so nothing is served as
    open and no stale `can_*` capability outlives the owner.
    """

    run.ended_at = observed_at
    run.exit_status = "stale_run_superseded"
    # Defense-in-depth: if an orphaned Console turn run is retired, settle its
    # turn row so it cannot remain non-terminal while its run is ended.
    for turn in (
        orm.query(LiveConsoleTurn)
        .filter(
            LiveConsoleTurn.run_id == str(run.id),
            LiveConsoleTurn.state.in_(("queued", "starting", "active", "draining")),
        )
        .all()
    ):
        turn.state = "failed"
        turn.terminal_at = observed_at
        turn.updated_at = observed_at
        turn.error = "superseded_by_helm_resume"
        receipt = orm.get(LiveSessionInputReceipt, turn.receipt_id)
        if receipt is not None and receipt.status in {"queued", "delivering"}:
            receipt.status = "failed"
            receipt.updated_at = observed_at
    for connection in (
        orm.query(LiveSessionConnection)
        .filter(
            LiveSessionConnection.run_id == str(run.id),
            LiveSessionConnection.released_at.is_(None),
        )
        .all()
    ):
        connection.state = "ended"
        connection.released_at = observed_at
        connection.last_health_at = observed_at
        connection.can_send_input = 0
        connection.can_interrupt = 0
        connection.can_terminate = 0
        connection.can_tail_output = 0
        connection.can_resume = 0


def _row_dto(
    row,
    *,
    fields: frozenset[str] | None = None,
    text_limits: dict[str, int] | None = None,
) -> dict[str, Any] | None:
    if row is None:
        return None
    limits = text_limits or {}
    result: dict[str, Any] = {}
    for key, value in row.items():
        if fields is not None and key not in fields:
            continue
        if isinstance(value, datetime):
            result[key] = _encode_datetime(value)
        elif isinstance(value, UUID):
            result[key] = str(value)
        elif isinstance(value, str):
            result[key] = _truncate_utf8(value, limits.get(key, 255))
        else:
            result[key] = value
    return result


def _bounded_pause_projection(value: object, *, compact: bool) -> dict[str, Any] | None:
    if not isinstance(value, dict):
        return None
    result: dict[str, Any] = {}
    string_limits = {
        "id": 128,
        "request_key": 255,
        "session_id": 64,
        "runtime_key": 255,
        "kind": 64,
        "status": 32,
        "provider": 64,
        "title": 96 if compact else 160,
        "summary": 128 if compact else 256,
        "tool_name": 128,
        "occurred_at": 64,
        "last_seen_at": 64,
        "resolved_at": 64,
        "expires_at": 64,
    }
    for key, maximum in string_limits.items():
        raw = value.get(key)
        result[key] = _truncate_utf8(str(raw), maximum) if raw is not None else None
    result["can_respond"] = bool(value.get("can_respond"))
    questions: list[dict[str, Any]] = []
    for raw_question in value.get("questions", [])[:3] if isinstance(value.get("questions"), list) else []:
        if not isinstance(raw_question, dict):
            continue
        options: list[dict[str, str | None]] = []
        for raw_option in raw_question.get("options", [])[:4] if isinstance(raw_question.get("options"), list) else []:
            if not isinstance(raw_option, dict):
                continue
            options.append(
                {
                    "label": _truncate_utf8(str(raw_option.get("label") or ""), 32 if compact else 48),
                    "description": (
                        _truncate_utf8(
                            str(raw_option["description"]),
                            32 if compact else 64,
                        )
                        if raw_option.get("description")
                        else None
                    ),
                    "value": (
                        _truncate_utf8(str(raw_option["value"]), 32 if compact else 48) if raw_option.get("value") is not None else None
                    ),
                }
            )
        questions.append(
            {
                "id": _truncate_utf8(str(raw_question.get("id") or ""), 128),
                "header": (_truncate_utf8(str(raw_question["header"]), 48 if compact else 64) if raw_question.get("header") else None),
                "question": _truncate_utf8(
                    str(raw_question.get("question") or "Answer required"),
                    128 if compact else 192,
                ),
                "multi_select": bool(raw_question.get("multi_select")),
                "options": options,
            }
        )
    result["questions"] = questions
    return result


def _truncate_utf8(value: str, maximum_bytes: int) -> str:
    encoded = value.encode("utf-8")
    if len(encoded) <= maximum_bytes:
        return value
    return encoded[:maximum_bytes].decode("utf-8", errors="ignore")


def _jsonable_catalog_value(value: Any) -> Any:
    if isinstance(value, datetime):
        return _encode_datetime(value)
    if isinstance(value, UUID):
        return str(value)
    if isinstance(value, dict):
        return {str(key): _jsonable_catalog_value(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_jsonable_catalog_value(item) for item in value]
    return value


def _decode_json_object(value: object) -> dict[str, Any]:
    if value is None:
        return {}
    if isinstance(value, dict):
        return dict(value)
    try:
        decoded = json.loads(str(value or "{}"))
    except json.JSONDecodeError as exc:
        raise RuntimeError("catalog receipt JSON is invalid") from exc
    if decoded is None:
        return {}
    if not isinstance(decoded, dict):
        raise RuntimeError("catalog receipt JSON is not an object")
    return decoded


def _non_negative_int(value: object, field: str) -> int:
    if type(value) is not int or value < 0:
        raise ValueError(f"{field} must be a non-negative integer")
    return value


def _u64_key(value: int) -> str:
    if not 0 <= value < 1 << 64:
        raise ValueError("value exceeds u64")
    return f"{value:020d}"


def _parse_iso_utc(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        return _as_aware_utc(value)
    if not isinstance(value, str) or not value.strip():
        return None
    try:
        return _as_aware_utc(datetime.fromisoformat(value.strip().replace("Z", "+00:00")))
    except ValueError:
        return None


def _canonical_decimal_str(value: Any) -> str | None:
    """Format finite numbers as decimal strings so FactHead canonical JSON forbids floats cleanly."""
    if not isinstance(value, (int, float)) or isinstance(value, bool):
        return None
    numeric = float(value)
    if not math.isfinite(numeric):
        return None
    formatted = f"{numeric:.6f}".rstrip("0").rstrip(".")
    return "0" if formatted in {"", "-0"} else formatted


# A session's newest turn failures its provider reported outside its transcript.
_RUNTIME_FAILURES_KEPT = 8


def _sanitize_runtime_failure(raw: Mapping[str, Any], *, occurred_at: datetime) -> dict[str, Any] | None:
    error = str(raw.get("error") or "").strip()[:2000]
    if not error:
        return None
    failure: dict[str, Any] = {"at": occurred_at.isoformat(), "error": error}
    for key, limit in (("details", 2000), ("error_type", 64)):
        value = str(raw.get(key) or "").strip()[:limit]
        if value:
            failure[key] = value
    return failure


def runtime_failure_facts(runtime_meta: object) -> list[dict[str, Any]]:
    """The turn failures a provider reported by hook, served as ``step.api_error`` facts.

    Claude reports some failed turns (a rejected key or sign-in) only through
    its StopFailure hook, never in its transcript. Served beside the transcript's
    facts, with no source position, they reach the session headline and the
    timeline through the same path as a transcript's own API error.
    """

    if isinstance(runtime_meta, str):
        try:
            runtime_meta = json.loads(runtime_meta)
        except ValueError:
            return []
    if not isinstance(runtime_meta, Mapping):
        return []
    facts: list[dict[str, Any]] = []
    for failure in runtime_meta.get("provider_failures") or []:
        if not isinstance(failure, Mapping) or not failure.get("at") or not failure.get("error"):
            continue
        payload = {key: failure[key] for key in ("error", "details", "error_type") if failure.get(key)}
        payload["terminal"] = True
        payload["source"] = "hook"
        facts.append(
            {
                "kind": "step.api_error",
                "at": str(failure["at"]),
                "source_epoch": "hook",
                "source_position": None,
                "payload": payload,
                "commit_seq": "0",
            }
        )
    return facts


# The owner an auth-disabled (trial) instance creates; zerg.services.single_tenant.OSS_DEFAULT_EMAIL.
_OSS_TRIAL_OWNER_EMAIL = "local@zerg"


def _is_oss_trial_owner(row) -> bool:
    return row["provider"] == "local" and str(row["email"]).casefold() == _OSS_TRIAL_OWNER_EMAIL


def _user_dto(row) -> dict[str, Any]:
    return {
        "id": row["id"],
        "email": row["email"],
        "provider": row["provider"],
        "provider_user_id": row["provider_user_id"],
        "cp_user_id": row["cp_user_id"],
        "email_verified": bool(row["email_verified"]),
        "is_active": bool(row["is_active"]),
        "role": str(row["role"]),
        "display_name": row["display_name"],
        "avatar_url": row["avatar_url"],
        "prefs": row["prefs"],
        "context": row["context"] or {},
        "last_login": _encode_datetime(row["last_login"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


@contextmanager
def _read_snapshot(engine: Engine):
    """Open a real SQLite read transaction under pysqlite legacy mode."""

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN")
        try:
            yield connection
        finally:
            connection.rollback()


class _StageTimer:
    """Attribute a slow write to a stage rather than to the whole function.

    Deliberately dumb: a dict of elapsed milliseconds and one log line. It exists
    because the alternative was reasoning about which of six plausible stages
    costs a second, and reasoning is what produced two wrong hypotheses before
    this one.
    """

    __slots__ = ("_dimensions", "_label", "_last", "_stages", "_started")

    def __init__(self, label: str) -> None:
        self._label = label
        self._stages: dict[str, float] = {}
        self._started = time.perf_counter()
        self._last = self._started
        self._dimensions: dict[str, int | str] = {}

    def annotate(self, **dimensions: int | str) -> None:
        self._dimensions.update(dimensions)

    def mark(self, name: str) -> None:
        """Close the stage that ends here.

        A mark rather than a wrapping block: the stages are long multi-line
        statements, and re-indenting them to instrument them would make the diff
        about formatting instead of about measurement.
        """

        now = time.perf_counter()
        self._stages[name] = self._stages.get(name, 0.0) + (now - self._last) * 1000.0
        self._last = now

    def log_if_slow(self) -> None:
        total_ms = (time.perf_counter() - self._started) * 1000.0
        if total_ms < _STAGE_TIMER_SLOW_MS:
            return
        # Unmeasured time is the transaction's own commit plus anything not
        # wrapped. That is a real answer, so name it rather than let it hide in
        # the gap between the stages and the total.
        measured = sum(self._stages.values())
        breakdown = " ".join(f"{name}={value:.0f}ms" for name, value in sorted(self._stages.items(), key=lambda item: -item[1]))
        dimensions = " ".join(f"{name}={value}" for name, value in sorted(self._dimensions.items()))
        logging.getLogger(__name__).warning(
            "%s took %.0fms: %s unmeasured=%.0fms %s",
            self._label,
            total_ms,
            breakdown,
            max(0.0, total_ms - measured),
            dimensions,
        )


@contextmanager
def _write_transaction(engine: Engine, *, timer: _StageTimer | None = None):
    """Acquire SQLite's write reservation before mutation read-checks."""

    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN IMMEDIATE")
        if timer is not None:
            timer.mark("begin")
        try:
            yield connection
            connection.commit()
            if timer is not None:
                timer.mark("commit")
        except BaseException:
            connection.rollback()
            raise
        finally:
            if timer is not None:
                timer.log_if_slow()


def _as_aware_utc(value: datetime | None) -> datetime | None:
    if value is None:
        return None
    if value.tzinfo is None:
        return value.replace(tzinfo=UTC)
    return value.astimezone(UTC)


def _encode_datetime(value: datetime | None) -> str | None:
    normalized = _as_aware_utc(value)
    return normalized.isoformat() if normalized is not None else None


def _resolve_session_owner_id(connection: Any, *, session_id: str) -> str | None:
    """Resolve the durable owner binding for one session, or None when unbound."""

    live_owner = connection.execute(select(LiveSession.owner_id).where(LiveSession.session_id == session_id)).scalar_one_or_none()
    if live_owner is not None:
        return str(live_owner)
    storage_owner = connection.execute(select(StorageSession.owner_id).where(StorageSession.session_id == session_id)).scalar_one_or_none()
    if storage_owner is not None:
        return str(storage_owner)

    # A Helm launch binds its owner on the attempt row before any transcript
    # ingest exists, so it is the only durable owner a freshly launched
    # managed session has. Ambiguous attempts bind nothing.
    launch_owners = {
        str(row.owner_id)
        for row in connection.execute(
            select(LiveSessionLaunchAttempt.owner_id).where(
                LiveSessionLaunchAttempt.session_id == session_id,
                LiveSessionLaunchAttempt.owner_id.is_not(None),
            )
        )
    }
    if len(launch_owners) == 1:
        return launch_owners.pop()

    catalog_origin = connection.execute(
        select(LiveSessionCatalog.origin_kind).where(LiveSessionCatalog.session_id == session_id)
    ).scalar_one_or_none()
    if catalog_origin != "console":
        return None
    outbox_owner = connection.execute(
        select(func.json_extract(LiveArchiveOutbox.payload_json, "$.session.owner_id")).where(
            LiveArchiveOutbox.idempotency_key == f"console_session_create.v1:{session_id}"
        )
    ).scalar_one_or_none()
    return str(outbox_owner) if outbox_owner is not None else None


def _session_explicitly_belongs_to_owner(connection: Any, *, session_id: str, owner_id: int) -> bool:
    """Fail closed unless a durable row explicitly binds the session owner."""

    owner_exists = connection.execute(select(LiveUser.id).where(LiveUser.id == owner_id, LiveUser.is_active.is_(True))).scalar_one_or_none()
    if owner_exists is None:
        return False
    return _resolve_session_owner_id(connection, session_id=session_id) == str(owner_id)
