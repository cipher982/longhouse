"""Typed natural-grain live state writer for catalogd.

Replaces the generic EAV fact_heads/fact_receipts/fact_conflicts store with
three natural-grain tables updated atomically inside catalogd's single writer:

- ``live_session_state`` (PK ``session_id``): activity (per-source clips + 3
  independent clocks), delegation (per-source clips + bounded active-run
  lifecycle edges), and runtime metadata.
- ``live_resume_contracts`` (PK ``session_id``): retained continuation contract
  with half-window renewal coalescing; never resets on a new run and never
  wakes timeline viewers.
- ``live_session_connections`` (existing, 1:N per run/plane): observed control
  evidence columns on the durable connection row.

All SQLite DateTime columns are stored as naive UTC so bound range predicates
never compare ISO ``T`` against SQLite space separators.
"""

from __future__ import annotations

import json
import logging
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from typing import Literal
from typing import overload
from uuid import UUID

from sqlalchemy import Connection
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert
from sqlalchemy.exc import DBAPIError
from sqlalchemy.exc import SQLAlchemyError

from zerg.catalogd.models import FactHead
from zerg.catalogd.schema import catalog_meta
from zerg.machine_evidence import MAX_MACHINE_EVIDENCE_BYTES
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import canonical_value_json
from zerg.machine_evidence import machine_evidence_bytes
from zerg.machine_evidence import validate_machine_evidence_identities
from zerg.models.live_store import LiveResumeContract
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread

logger = logging.getLogger(__name__)

MAX_REDUCER_FACTS = 256
MAX_VALUE_JSON_BYTES = 4 * 1024
MAX_DELEGATION_VALUE_JSON_BYTES = 256 * 1024
MAX_RAW_LOCATOR_BYTES = 1024
MAX_HEADS_PER_FAMILY = 2_048

_MAX_SOURCE_CLIPS = 4
_MAX_DELEGATION_EDGES = 256
_ACTIVITY_RUNNING_KINDS = frozenset({"thinking", "running"})

# Heartbeat families stored on served live state tables.
# `run` terminal facts are still validated and acted on by
# `_apply_exact_run_terminal_evidence`; `process`, `transcript`, and
# `readiness` are never read on any served path.
_SERVED_HEARTBEAT_FACT_FAMILIES = frozenset({"activity", "control", "continuation"})


@dataclass(frozen=True, slots=True)
class ReducerFact:
    family: str
    subject_key: str
    source: str
    source_epoch: str
    source_seq: int | None
    dedupe_key: str
    evidence_hash: str
    value: dict[str, Any]
    observed_at: datetime | None
    session_id: str | None = None
    valid_until: datetime | None = None
    raw_locator: str | None = None
    value_json: str | None = field(default=None, compare=False, repr=False)


@dataclass(frozen=True, slots=True)
class PreparedHeartbeatEvidence:
    """One heartbeat's evidence, validated off the writer thread."""

    status: str
    facts: tuple[ReducerFact, ...] = ()
    error: Exception | None = None


def _current_commit_seq(connection: Connection) -> int:
    value = connection.execute(select(catalog_meta.c.commit_seq).where(catalog_meta.c.singleton == 1)).scalar_one()
    if type(value) is not int or value < 0:
        raise RuntimeError("catalog commit_seq is invalid")
    return value


def _advance_commit_seq(connection: Connection, at: datetime) -> int:
    return int(
        connection.execute(
            update(catalog_meta)
            .where(catalog_meta.c.singleton == 1)
            .values(commit_seq=catalog_meta.c.commit_seq + 1, updated_at=at.isoformat())
            .returning(catalog_meta.c.commit_seq)
        ).scalar_one()
    )


def _parse_wire_datetime(value: object, field_name: str, *, nullable: bool = False) -> datetime | None:
    if value is None and nullable:
        return None
    if not isinstance(value, str):
        raise ValueError(f"machine evidence {field_name} must be an RFC3339 string")
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00")).astimezone(UTC)
    except ValueError as exc:
        raise ValueError(f"machine evidence {field_name} must be an RFC3339 string") from exc


def reducer_facts_from_machine_evidence(evidence: object) -> list[ReducerFact]:
    """Validate and extract the bounded evidence-eligible subset of schema v3."""

    if not isinstance(evidence, dict) or evidence.get("schema_version") != 3:
        return []

    facts: list[ReducerFact] = []
    for identity in validate_machine_evidence_identities(evidence):
        value = identity.value
        observed_at = _parse_wire_datetime(value.get("observed_at"), "observed_at")
        valid_until = _parse_wire_datetime(value.get("valid_until"), "valid_until", nullable=True)
        raw_locator = value.get("raw_locator")
        if raw_locator is not None and isinstance(raw_locator, str) and len(raw_locator.encode()) > MAX_RAW_LOCATOR_BYTES:
            raise ValueError("fact raw_locator exceeds bound")
        value_limit = MAX_DELEGATION_VALUE_JSON_BYTES if identity.family == "delegation" else MAX_VALUE_JSON_BYTES
        if len(identity.value_json.encode()) > value_limit:
            raise ValueError("fact value exceeds bound")
        facts.append(
            ReducerFact(
                family=identity.family,
                subject_key=identity.subject_key,
                source=identity.source,
                source_epoch=identity.source_epoch,
                source_seq=identity.source_seq,
                dedupe_key=identity.dedupe_key,
                evidence_hash=identity.evidence_hash,
                value=value,
                observed_at=observed_at,
                session_id=value.get("session_id") if isinstance(value.get("session_id"), str) else None,
                valid_until=valid_until,
                raw_locator=raw_locator if isinstance(raw_locator, str) else None,
                value_json=identity.value_json,
            )
        )
    return facts


@dataclass
class StateWriteResult:
    changed_sessions: set[str] = field(default_factory=set)
    activity_writes: int = 0
    delegation_writes: int = 0
    edge_writes: int = 0
    control_writes: int = 0
    continuation_writes: int = 0
    continuation_coalesced: int = 0
    runtime_meta_writes: int = 0
    duplicates: int = 0
    stale: int = 0
    conflicts: int = 0

    @property
    def changed_heads(self) -> int:
        return (
            self.activity_writes
            + self.delegation_writes
            + self.edge_writes
            + self.control_writes
            + self.continuation_writes
            + self.runtime_meta_writes
        )


def _as_aware_utc(value: datetime | str | None) -> datetime | None:
    if value is None:
        return None
    if isinstance(value, str):
        raw = value.strip()
        if not raw:
            return None
        if raw.endswith("Z"):
            raw = raw[:-1] + "+00:00"
        try:
            parsed = datetime.fromisoformat(raw)
        except ValueError:
            return None
        return parsed.astimezone(UTC) if parsed.tzinfo is not None else parsed.replace(tzinfo=UTC)
    if value.tzinfo is None:
        return value.replace(tzinfo=UTC)
    return value.astimezone(UTC)


def _to_naive_utc(value: datetime | str | None) -> datetime | None:
    aware = _as_aware_utc(value)
    return aware.replace(tzinfo=None) if aware is not None else None


def _iso_utc(value: datetime | str | None) -> str | None:
    aware = _as_aware_utc(value)
    return aware.isoformat().replace("+00:00", "Z") if aware is not None else None


def _decode_json_map(raw: str | None) -> dict[str, Any]:
    if not raw:
        return {}
    try:
        parsed = json.loads(raw)
    except (TypeError, ValueError):
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _encode_json(value: Any) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def _latest_run_ids_for_sessions(connection: Connection, session_ids: Sequence[str]) -> dict[str, str]:
    """Resolve each session's latest durable run_id on its primary root thread."""
    if not session_ids:
        return {}
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    ranked = (
        select(
            thread_table.c.session_id,
            run_table.c.id.label("run_id"),
            func.row_number()
            .over(
                partition_by=thread_table.c.session_id,
                order_by=(run_table.c.started_at.desc(), run_table.c.id.desc()),
            )
            .label("rn"),
        )
        .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
        .where(
            thread_table.c.session_id.in_(sorted(set(session_ids))),
            thread_table.c.branch_kind == "root",
            thread_table.c.is_primary == 1,
        )
        .subquery()
    )
    rows = connection.execute(select(ranked.c.session_id, ranked.c.run_id).where(ranked.c.rn == 1)).all()
    return {str(row.session_id): str(row.run_id) for row in rows if row.run_id}


def _strip_continuation_timestamps(value: Mapping[str, Any]) -> dict[str, Any]:
    return {k: v for k, v in value.items() if k not in {"observed_at", "valid_until"}}


def _materialize_activity_scalars(
    clips: Mapping[str, Mapping[str, Any]],
) -> tuple[str | None, str | None, str | None, str | None, datetime | None, datetime | None, datetime | None]:
    """Pick the winning clip for SQL visibility columns.

    Matches _effective_head ordering (latest observed_at, deterministic source tiebreak)
    and keeps the widest valid_until across running clips so SQL visibility never
    under-includes a dual-source session.
    """
    best_key: tuple[datetime, str] | None = None
    best_clip: Mapping[str, Any] | None = None
    max_running_valid_until: datetime | None = None
    for source, clip in clips.items():
        if not isinstance(clip, Mapping):
            continue
        obs = _as_aware_utc(clip.get("observed_at"))
        if obs is None:
            continue
        kind = str(clip.get("kind") or "").strip().lower()
        val_until = _as_aware_utc(clip.get("valid_until"))
        if kind in _ACTIVITY_RUNNING_KINDS and val_until is not None:
            if max_running_valid_until is None or val_until > max_running_valid_until:
                max_running_valid_until = val_until
        key = (obs, str(source))
        if best_key is None or key > best_key:
            best_key = key
            best_clip = clip
    if best_clip is None:
        return None, None, None, None, None, None, None
    winner_valid = _as_aware_utc(best_clip.get("valid_until"))
    effective_valid = winner_valid
    if max_running_valid_until is not None and (effective_valid is None or max_running_valid_until > effective_valid):
        effective_valid = max_running_valid_until
    return (
        str(best_clip.get("kind") or "").strip() or None,
        str(best_clip.get("raw_kind") or best_clip.get("kind") or "").strip() or None,
        str(best_clip.get("tool_name") or "").strip() or None,
        str(best_clip.get("source") or "").strip() or None,
        _to_naive_utc(best_clip.get("observed_at")),
        _to_naive_utc(best_clip.get("received_at")),
        _to_naive_utc(effective_valid),
    )


def _materialize_delegation_scalars(clips: Mapping[str, Mapping[str, Any]]) -> tuple[int, datetime | None]:
    """Fold per-source delegation clips into indexed visibility scalars.

    Over-includes safely across dual sources (e.g. claude_console carrying shell
    items while claude_hook carries agents) so SQL visibility never misses a
    session with pending work.
    """
    max_count = 0
    max_valid_until: datetime | None = None
    for clip in clips.values():
        if not isinstance(clip, Mapping):
            continue
        raw_count = clip.get("count")
        count = raw_count if type(raw_count) is int and raw_count >= 0 else 0
        val_until = _as_aware_utc(clip.get("valid_until"))
        if count > max_count:
            max_count = count
        if count > 0 and val_until is not None:
            if max_valid_until is None or val_until > max_valid_until:
                max_valid_until = val_until
    if max_valid_until is None:
        for clip in clips.values():
            if not isinstance(clip, Mapping):
                continue
            val_until = _as_aware_utc(clip.get("valid_until"))
            if val_until is not None and (max_valid_until is None or val_until > max_valid_until):
                max_valid_until = val_until
    return max_count, _to_naive_utc(max_valid_until)


def _apply_continuation_facts(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    received_at: datetime,
    commit_seq: int,
    result: StateWriteResult,
) -> None:
    if not facts:
        return
    table = LiveResumeContract.__table__
    session_ids = sorted({str(f.session_id) for f in facts if f.session_id})
    if not session_ids:
        return
    existing_by_session = {
        str(row["session_id"]): dict(row) for row in connection.execute(select(table).where(table.c.session_id.in_(session_ids))).mappings()
    }
    now_naive = _to_naive_utc(received_at) or datetime.now(UTC).replace(tzinfo=None)

    for fact in facts:
        session_id = str(fact.session_id or "").strip()
        if not session_id:
            continue
        value = fact.value
        obs_aware = _as_aware_utc(fact.observed_at) or _as_aware_utc(value.get("observed_at"))
        val_aware = _as_aware_utc(fact.valid_until) or _as_aware_utc(value.get("valid_until"))
        if obs_aware is None or val_aware is None:
            continue
        existing = existing_by_session.get(session_id)
        if existing is not None:
            stored_obs = _as_aware_utc(existing["observed_at"])
            stored_val = _as_aware_utc(existing["valid_until"])
            if stored_obs is not None:
                if obs_aware < stored_obs:
                    result.stale += 1
                    continue
                if obs_aware == stored_obs:
                    if existing["evidence_hash"] == fact.evidence_hash:
                        result.duplicates += 1
                        continue
                    result.conflicts += 1
                    logger.warning(
                        "state_writer continuation conflict session=%s source=%s observed_at=%s",
                        session_id,
                        fact.source,
                        obs_aware.isoformat(),
                    )
                    continue
                # Half-window renewal coalescing (ports fact_reducer.coalesce_renewals).
                if stored_val is not None:
                    window = stored_val - stored_obs
                    if window.total_seconds() > 0 and obs_aware < stored_obs + (window / 2):
                        stored_shape = {
                            "contract_state": existing["contract_state"],
                            "provider": existing["provider"],
                            "provider_session_id": existing["provider_session_id"],
                            "cwd": existing["cwd"],
                            "unavailable_reason": existing["unavailable_reason"],
                            "source": existing["source"],
                        }
                        incoming_shape = {
                            "contract_state": str(value.get("contract_state") or ""),
                            "provider": str(value.get("provider") or "") or None,
                            "provider_session_id": str(value.get("provider_session_id") or "") or None,
                            "cwd": str(value.get("cwd") or "") or None,
                            "unavailable_reason": str(value.get("unavailable_reason") or "") or None,
                            "source": str(fact.source),
                        }
                        if stored_shape == incoming_shape:
                            result.continuation_coalesced += 1
                            continue
        row_values = {
            "session_id": session_id,
            "contract_state": str(value.get("contract_state") or "invalid"),
            "provider": str(value.get("provider") or "").strip() or None,
            "provider_session_id": str(value.get("provider_session_id") or "").strip() or None,
            "cwd": str(value.get("cwd") or "").strip() or None,
            "unavailable_reason": str(value.get("unavailable_reason") or "").strip() or None,
            "source": str(fact.source),
            "observed_at": _to_naive_utc(obs_aware),
            "valid_until": _to_naive_utc(val_aware),
            "evidence_hash": fact.evidence_hash,
            "updated_commit_seq": commit_seq,
            "updated_at": now_naive,
        }
        stmt = sqlite_insert(table).values(**row_values)
        stmt = stmt.on_conflict_do_update(
            index_elements=[table.c.session_id],
            set_={k: v for k, v in row_values.items() if k != "session_id"},
        )
        connection.execute(stmt)
        existing_by_session[session_id] = row_values
        result.continuation_writes += 1


def _apply_control_facts(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    commit_seq: int,
    result: StateWriteResult,
    prefetched_connections: Mapping[tuple[str, str, str], Mapping[str, Any]] | None = None,
) -> None:
    if not facts:
        return
    conn_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__

    parsed: list[tuple[ReducerFact, str, str, str, str]] = []
    adapter_ids: set[str] = set()
    for fact in facts:
        value = fact.value
        session_id = str(value.get("session_id") or fact.session_id or "").strip()
        run_id = str(value.get("run_id") or "").strip()
        connection_id = str(value.get("connection_id") or "").strip()
        generation = str(value.get("lease_generation") or "").strip()
        if not (session_id and run_id and connection_id and generation):
            continue
        parsed.append((fact, session_id, run_id, connection_id, generation))
        adapter_ids.add(connection_id)
    if not parsed:
        return

    if prefetched_connections is not None:
        rows_by_coord: dict[tuple[str, str, str], dict[str, Any]] = {coord: dict(row) for coord, row in prefetched_connections.items()}
    else:
        rows_by_coord = {}
        for row in connection.execute(
            select(
                conn_table.c.id,
                conn_table.c.run_id,
                conn_table.c.adapter_connection_id,
                conn_table.c.lease_generation,
                conn_table.c.state,
                conn_table.c.released_at,
                conn_table.c.last_health_at,
                conn_table.c.control_observed_at,
                conn_table.c.control_valid_until,
                conn_table.c.control_evidence_hash,
                run_table.c.provider,
                run_table.c.ended_at,
                thread_table.c.session_id.label("thread_session_id"),
            )
            .select_from(
                conn_table.join(run_table, run_table.c.id == conn_table.c.run_id).join(
                    thread_table, thread_table.c.id == run_table.c.thread_id
                )
            )
            .where(
                conn_table.c.adapter_connection_id.in_(sorted(adapter_ids)),
                conn_table.c.released_at.is_(None),
            )
        ).mappings():
            coord = (str(row["run_id"]), str(row["adapter_connection_id"] or ""), str(row["lease_generation"] or ""))
            rows_by_coord[coord] = dict(row)

    for fact, session_id, run_id, connection_id, generation in parsed:
        row = rows_by_coord.get((run_id, connection_id, generation))
        if row is None or str(row["thread_session_id"]) != session_id:
            continue
        if row["ended_at"] is not None or row["released_at"] is not None:
            continue
        value = fact.value
        obs_aware = _as_aware_utc(fact.observed_at) or _as_aware_utc(value.get("observed_at"))
        ttl_ms = value.get("lease_ttl_ms")
        if obs_aware is None or type(ttl_ms) is not int or ttl_ms <= 0:
            continue
        state_str = str(value.get("state") or "").strip().lower()
        row_state = str(row["state"] or "").strip().lower()
        last_health = _as_aware_utc(row["last_health_at"])
        anchor = obs_aware
        if last_health is not None and row_state == state_str and state_str in {"attached", "degraded"} and last_health > anchor:
            anchor = last_health
        valid_until_aware = anchor + timedelta(milliseconds=ttl_ms)
        stored_obs = _as_aware_utc(row["control_observed_at"])
        if stored_obs is not None:
            if obs_aware < stored_obs:
                result.stale += 1
                continue
            if obs_aware == stored_obs:
                if row["control_evidence_hash"] == fact.evidence_hash:
                    stored_valid = _as_aware_utc(row["control_valid_until"])
                    if stored_valid is None or valid_until_aware > stored_valid:
                        connection.execute(
                            update(conn_table)
                            .where(conn_table.c.id == row["id"])
                            .values(control_valid_until=_to_naive_utc(valid_until_aware))
                        )
                    result.duplicates += 1
                    continue
                result.conflicts += 1
                logger.warning(
                    "state_writer control conflict session=%s connection=%s observed_at=%s",
                    session_id,
                    connection_id,
                    obs_aware.isoformat(),
                )
                continue
        terminal_attached = value.get("terminal_attached")
        granted_ops = value.get("granted_operations")
        granted_ops_json = _encode_json(granted_ops) if isinstance(granted_ops, list) else "[]"
        connection.execute(
            update(conn_table)
            .where(conn_table.c.id == row["id"])
            .values(
                control_source=str(fact.source),
                control_state=state_str or None,
                control_observed_at=_to_naive_utc(obs_aware),
                control_lease_ttl_ms=ttl_ms,
                control_terminal_attached=1 if terminal_attached is True else (0 if terminal_attached is False else None),
                control_granted_ops_json=granted_ops_json,
                control_evidence_hash=fact.evidence_hash,
                control_valid_until=_to_naive_utc(valid_until_aware),
            )
        )
        row["control_observed_at"] = _to_naive_utc(obs_aware)
        row["control_evidence_hash"] = fact.evidence_hash
        result.control_writes += 1
        result.changed_sessions.add(session_id)


def apply_state_from_facts(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    received_at: datetime,
    commit_seq: int,
    runtime_asserted_by_session: Mapping[str, datetime] | None = None,
    received_at_by_fact_key: Mapping[tuple[str, str, str, str], datetime] | None = None,
    prefetched_connections: Mapping[tuple[str, str, str], Mapping[str, Any]] | None = None,
) -> StateWriteResult:
    """Apply validated reducer facts onto the 3 natural-grain live state tables."""
    result = StateWriteResult()
    received_aware = _as_aware_utc(received_at) or datetime.now(UTC)
    received_naive = _to_naive_utc(received_aware)
    received_iso = _iso_utc(received_aware)

    continuation_facts: list[ReducerFact] = []
    control_facts: list[ReducerFact] = []
    session_facts: dict[str, list[ReducerFact]] = {}

    for fact in facts:
        if fact.family == "continuation":
            continuation_facts.append(fact)
        elif fact.family == "control":
            control_facts.append(fact)
        elif fact.family in {"activity", "delegation", "delegation_lifecycle", "runtime_meta"}:
            if fact.session_id:
                session_facts.setdefault(str(fact.session_id), []).append(fact)

    _apply_continuation_facts(connection, continuation_facts, received_at=received_aware, commit_seq=commit_seq, result=result)
    _apply_control_facts(
        connection,
        control_facts,
        commit_seq=commit_seq,
        result=result,
        prefetched_connections=prefetched_connections,
    )

    touched_sessions = sorted(set(session_facts) | (set(runtime_asserted_by_session) if runtime_asserted_by_session else set()))
    if not touched_sessions:
        return result

    state_table = LiveSessionState.__table__
    existing_states = {
        str(row["session_id"]): dict(row)
        for row in connection.execute(select(state_table).where(state_table.c.session_id.in_(touched_sessions))).mappings()
    }
    latest_runs = _latest_run_ids_for_sessions(connection, touched_sessions)

    for session_id in touched_sessions:
        stored = existing_states.get(session_id)
        latest_run_id = latest_runs.get(session_id)

        activity_run_id: str | None = stored["activity_run_id"] if stored else None
        activity_clips: dict[str, dict[str, Any]] = _decode_json_map(stored["activity_sources_json"]) if stored else {}
        activity_asserted_at: datetime | None = _as_aware_utc(stored["activity_asserted_at"]) if stored else None

        delegation_run_id: str | None = stored["delegation_run_id"] if stored else None
        delegation_clips: dict[str, dict[str, Any]] = _decode_json_map(stored["delegation_sources_json"]) if stored else {}
        delegation_edges: dict[str, dict[str, Any]] = _decode_json_map(stored["delegation_edges_json"]) if stored else {}

        runtime_meta_json: str | None = stored["runtime_meta_json"] if stored else None
        runtime_meta_updated_at: datetime | None = _as_aware_utc(stored["runtime_meta_updated_at"]) if stored else None

        dirty = False
        activity_dirty = False
        delegation_dirty = False

        # Independent clock #3: runtime heartbeat assertions advance monotonically,
        # never gated on activity observation content advancing.
        if runtime_asserted_by_session and session_id in runtime_asserted_by_session:
            incoming_asserted = _as_aware_utc(runtime_asserted_by_session[session_id])
            if incoming_asserted is not None and (activity_asserted_at is None or incoming_asserted > activity_asserted_at):
                activity_asserted_at = incoming_asserted
                dirty = True

        for fact in session_facts.get(session_id, ()):
            value = fact.value
            obs_aware = _as_aware_utc(fact.observed_at) or _as_aware_utc(value.get("observed_at"))
            if obs_aware is None:
                continue

            if fact.family == "activity":
                run_id = str(value.get("run_id") or fact.source_epoch or "").strip()
                if not run_id:
                    continue
                if latest_run_id is not None and run_id != latest_run_id:
                    continue
                if activity_run_id != run_id:
                    activity_run_id = run_id
                    activity_clips = {}
                source = str(fact.source)
                prev = activity_clips.get(source)
                if isinstance(prev, Mapping):
                    prev_obs = _as_aware_utc(prev.get("observed_at"))
                    if prev_obs is not None:
                        if obs_aware < prev_obs:
                            result.stale += 1
                            continue
                        if obs_aware == prev_obs:
                            if prev.get("evidence_hash") == fact.evidence_hash:
                                result.duplicates += 1
                                continue
                            # Equal observed_at + different content: never move received_at (prevents lease forgery).
                            result.conflicts += 1
                            logger.warning(
                                "state_writer activity conflict session=%s source=%s observed_at=%s",
                                session_id,
                                source,
                                obs_aware.isoformat(),
                            )
                            continue
                valid_until = _as_aware_utc(fact.valid_until) or _as_aware_utc(value.get("valid_until")) or obs_aware
                fact_received = (
                    _as_aware_utc(received_at_by_fact_key.get((fact.family, fact.subject_key, fact.source, fact.source_epoch)))
                    if received_at_by_fact_key is not None
                    else None
                ) or received_aware
                activity_clips[source] = {
                    "authority_class": str(value.get("authority_class") or "provider_runtime"),
                    "provider": value.get("provider"),
                    "session_id": session_id,
                    "run_id": run_id,
                    "kind": value.get("kind"),
                    "raw_kind": value.get("raw_kind") or value.get("kind"),
                    "tool_name": value.get("tool_name"),
                    "source": source,
                    "observed_at": _iso_utc(obs_aware),
                    "valid_until": _iso_utc(valid_until),
                    "received_at": _iso_utc(fact_received),
                    "evidence_hash": fact.evidence_hash,
                }
                if len(activity_clips) > _MAX_SOURCE_CLIPS:
                    keep = sorted(
                        activity_clips,
                        key=lambda s: _as_aware_utc(activity_clips[s].get("observed_at")) or datetime.min.replace(tzinfo=UTC),
                    )[-_MAX_SOURCE_CLIPS:]
                    activity_clips = {s: activity_clips[s] for s in keep}
                activity_dirty = True
                dirty = True
                result.activity_writes += 1

            elif fact.family == "delegation":
                run_id = str(value.get("run_id") or fact.source_epoch or "").strip()
                if not run_id:
                    continue
                if latest_run_id is not None and run_id != latest_run_id:
                    continue
                if delegation_run_id != run_id:
                    delegation_run_id = run_id
                    delegation_clips = {}
                    delegation_edges = {}
                source = str(fact.source)
                prev = delegation_clips.get(source)
                if isinstance(prev, Mapping):
                    if prev.get("evidence_hash") == fact.evidence_hash:
                        result.duplicates += 1
                        continue
                    prev_obs = _as_aware_utc(prev.get("observed_at"))
                    if prev_obs is not None:
                        if obs_aware < prev_obs:
                            result.stale += 1
                            continue
                        if obs_aware == prev_obs:
                            result.conflicts += 1
                            logger.warning(
                                "state_writer delegation conflict session=%s source=%s observed_at=%s",
                                session_id,
                                source,
                                obs_aware.isoformat(),
                            )
                            continue
                valid_until = _as_aware_utc(fact.valid_until) or _as_aware_utc(value.get("valid_until")) or obs_aware
                delegation_clips[source] = {
                    **value,
                    "session_id": session_id,
                    "run_id": run_id,
                    "source": source,
                    "observed_at": _iso_utc(obs_aware),
                    "valid_until": _iso_utc(valid_until),
                    "received_at": received_iso,
                    "evidence_hash": fact.evidence_hash,
                }
                if len(delegation_clips) > _MAX_SOURCE_CLIPS:
                    keep = sorted(
                        delegation_clips,
                        key=lambda s: _as_aware_utc(delegation_clips[s].get("observed_at")) or datetime.min.replace(tzinfo=UTC),
                    )[-_MAX_SOURCE_CLIPS:]
                    delegation_clips = {s: delegation_clips[s] for s in keep}
                delegation_dirty = True
                dirty = True
                result.delegation_writes += 1

            elif fact.family == "delegation_lifecycle":
                run_id = str(value.get("run_id") or fact.source_epoch or "").strip()
                if not run_id:
                    continue
                if latest_run_id is not None and run_id != latest_run_id:
                    continue
                if delegation_run_id is not None and delegation_run_id != run_id:
                    delegation_run_id = run_id
                    delegation_clips = {}
                    delegation_edges = {}
                elif delegation_run_id is None:
                    delegation_run_id = run_id
                raw_item = value.get("item")
                item = raw_item if isinstance(raw_item, Mapping) else {}
                agent_id = str(item.get("id") or fact.subject_key).strip()
                if not agent_id:
                    continue
                prev_edge = delegation_edges.get(agent_id)
                if isinstance(prev_edge, Mapping):
                    if prev_edge.get("evidence_hash") == fact.evidence_hash:
                        result.duplicates += 1
                        continue
                    prev_obs = _as_aware_utc(prev_edge.get("observed_at"))
                    if prev_obs is not None and obs_aware <= prev_obs:
                        result.stale += 1
                        continue
                delegation_edges[agent_id] = {
                    **value,
                    "session_id": session_id,
                    "run_id": run_id,
                    "source": str(fact.source),
                    "subject_key": fact.subject_key,
                    "observed_at": _iso_utc(obs_aware),
                    "received_at": received_iso,
                    "evidence_hash": fact.evidence_hash,
                }
                if len(delegation_edges) > _MAX_DELEGATION_EDGES:
                    keep_ids = sorted(
                        delegation_edges,
                        key=lambda k: _as_aware_utc(delegation_edges[k].get("observed_at")) or datetime.min.replace(tzinfo=UTC),
                    )[-_MAX_DELEGATION_EDGES:]
                    delegation_edges = {k: delegation_edges[k] for k in keep_ids}
                delegation_dirty = True
                dirty = True
                result.edge_writes += 1

            elif fact.family == "runtime_meta":
                incoming_meta_json = fact.value_json if fact.value_json is not None else canonical_value_json(value)
                if runtime_meta_updated_at is not None:
                    if obs_aware < runtime_meta_updated_at:
                        result.stale += 1
                        continue
                    if obs_aware == runtime_meta_updated_at and runtime_meta_json == incoming_meta_json:
                        result.duplicates += 1
                        continue
                runtime_meta_json = incoming_meta_json
                runtime_meta_updated_at = obs_aware
                dirty = True
                result.runtime_meta_writes += 1

        if not dirty:
            continue

        if activity_dirty or stored is None:
            (
                act_kind,
                act_raw_kind,
                act_tool,
                act_source,
                act_obs,
                act_recv,
                act_valid,
            ) = _materialize_activity_scalars(activity_clips)
        else:
            act_kind = stored["activity_kind"]
            act_raw_kind = stored["activity_raw_kind"]
            act_tool = stored["activity_tool"]
            act_source = stored["activity_source"]
            act_obs = stored["activity_observed_at"]
            act_recv = stored["activity_received_at"]
            act_valid = stored["activity_valid_until"]

        if delegation_dirty or stored is None:
            del_count, del_valid = _materialize_delegation_scalars(delegation_clips)
        else:
            del_count = int(stored["delegation_count"] or 0)
            del_valid = stored["delegation_valid_until"]

        row_values = {
            "session_id": session_id,
            "updated_commit_seq": commit_seq,
            "updated_at": received_naive,
            "activity_run_id": activity_run_id,
            "activity_kind": act_kind,
            "activity_raw_kind": act_raw_kind,
            "activity_tool": act_tool,
            "activity_source": act_source,
            "activity_observed_at": act_obs,
            "activity_received_at": act_recv,
            "activity_valid_until": act_valid,
            "activity_asserted_at": _to_naive_utc(activity_asserted_at),
            "activity_sources_json": _encode_json(activity_clips) if activity_clips else None,
            "delegation_run_id": delegation_run_id,
            "delegation_count": del_count,
            "delegation_valid_until": del_valid,
            "delegation_sources_json": _encode_json(delegation_clips) if delegation_clips else None,
            "delegation_edges_json": _encode_json(delegation_edges) if delegation_edges else None,
            "runtime_meta_json": runtime_meta_json,
            "runtime_meta_updated_at": _to_naive_utc(runtime_meta_updated_at),
        }
        stmt = sqlite_insert(state_table).values(**row_values)
        stmt = stmt.on_conflict_do_update(
            index_elements=[state_table.c.session_id],
            set_={k: v for k, v in row_values.items() if k != "session_id"},
        )
        connection.execute(stmt)
        result.changed_sessions.add(session_id)

    return result


def heads_from_typed_state(
    *,
    session_id: str,
    state_row: Mapping[str, Any] | None,
    connection_rows: Sequence[Mapping[str, Any]] = (),
    resume_row: Mapping[str, Any] | None = None,
) -> list[dict[str, Any]]:
    """Synthesize canonical projector head dicts from the 3 natural-grain tables.

    Used by the S1 parity test suite and by C3's read cutover before shrinking
    session_state_facts_projector.py.
    """
    heads: list[dict[str, Any]] = []
    state_seq = int(state_row.get("updated_commit_seq") or 0) if state_row else 0

    if state_row is not None:
        activity_clips = _decode_json_map(state_row.get("activity_sources_json"))
        for source, clip in activity_clips.items():
            if not isinstance(clip, Mapping):
                continue
            run_id = str(clip.get("run_id") or state_row.get("activity_run_id") or "")
            value = {
                "authority_class": clip.get("authority_class") or "provider_runtime",
                "provider": clip.get("provider"),
                "session_id": session_id,
                "run_id": run_id,
                "kind": clip.get("kind"),
                "raw_kind": clip.get("raw_kind") or clip.get("kind"),
                "tool_name": clip.get("tool_name"),
                "source": source,
                "observed_at": clip.get("observed_at"),
                "valid_until": clip.get("valid_until"),
            }
            heads.append(
                {
                    "family": "activity",
                    "session_id": session_id,
                    "subject_key": f"run:{run_id}",
                    "source": source,
                    "source_epoch": run_id,
                    "evidence_hash": clip.get("evidence_hash") or canonical_evidence_hash(value),
                    "value_json": canonical_value_json(value),
                    "valid_until": clip.get("valid_until"),
                    "updated_commit_seq": state_seq,
                    "received_at": clip.get("received_at"),
                }
            )

        delegation_clips = _decode_json_map(state_row.get("delegation_sources_json"))
        for source, clip in delegation_clips.items():
            if not isinstance(clip, Mapping):
                continue
            run_id = str(clip.get("run_id") or state_row.get("delegation_run_id") or "")
            value = {k: v for k, v in clip.items() if k not in {"received_at", "evidence_hash"}}
            heads.append(
                {
                    "family": "delegation",
                    "session_id": session_id,
                    "subject_key": f"run:{run_id}",
                    "source": source,
                    "source_epoch": run_id,
                    "evidence_hash": clip.get("evidence_hash") or canonical_evidence_hash(value),
                    "value_json": canonical_value_json(value),
                    "valid_until": clip.get("valid_until"),
                    "updated_commit_seq": state_seq,
                    "received_at": clip.get("received_at"),
                }
            )

        delegation_edges = _decode_json_map(state_row.get("delegation_edges_json"))
        registry_ids: set[str] = set()
        registry_tool_ids: set[str] = set()
        for clip in delegation_clips.values():
            if not isinstance(clip, Mapping):
                continue
            for item in [*(clip.get("items") or []), *(clip.get("recent_items") or [])]:
                if not isinstance(item, Mapping):
                    continue
                if isinstance(item.get("id"), str) and item["id"]:
                    registry_ids.add(item["id"])
                if isinstance(item.get("parent_tool_call_id"), str) and item["parent_tool_call_id"]:
                    registry_tool_ids.add(item["parent_tool_call_id"])
        for _agent_id, edge in delegation_edges.items():
            if not isinstance(edge, Mapping):
                continue
            raw_edge_item = edge.get("item")
            edge_item = raw_edge_item if isinstance(raw_edge_item, Mapping) else {}
            if delegation_clips:
                item_id = edge_item.get("id")
                tool_id = edge_item.get("parent_tool_call_id")
                if item_id not in registry_ids and not (tool_id and tool_id in registry_tool_ids):
                    continue
            run_id = str(edge.get("run_id") or state_row.get("delegation_run_id") or "")
            source = str(edge.get("source") or "claude_hook")
            subject_key = str(edge.get("subject_key") or f"run:{run_id}:agent:{_agent_id}")
            value = {k: v for k, v in edge.items() if k not in {"received_at", "evidence_hash", "subject_key"}}
            heads.append(
                {
                    "family": "delegation_lifecycle",
                    "session_id": session_id,
                    "subject_key": subject_key,
                    "source": source,
                    "source_epoch": run_id,
                    "evidence_hash": edge.get("evidence_hash") or canonical_evidence_hash(value),
                    "value_json": canonical_value_json(value),
                    "valid_until": None,
                    "updated_commit_seq": state_seq,
                    "received_at": edge.get("received_at"),
                }
            )

    for conn in connection_rows:
        if conn.get("control_observed_at") is None or conn.get("released_at") is not None:
            continue
        conn_id = str(conn.get("adapter_connection_id") or "").strip()
        gen = str(conn.get("lease_generation") or "").strip()
        run_id = str(conn.get("run_id") or "").strip()
        ttl_ms = conn.get("control_lease_ttl_ms")
        if not (conn_id and gen and run_id) or type(ttl_ms) is not int or ttl_ms <= 0:
            continue
        granted_ops = []
        raw_ops = conn.get("control_granted_ops_json")
        if isinstance(raw_ops, str) and raw_ops:
            try:
                parsed_ops = json.loads(raw_ops)
                if isinstance(parsed_ops, list):
                    granted_ops = parsed_ops
            except (TypeError, ValueError):
                granted_ops = []
        term = conn.get("control_terminal_attached")
        value = {
            "authority_class": "provider_control",
            "session_id": session_id,
            "run_id": run_id,
            "provider": conn.get("provider"),
            "connection_id": conn_id,
            "lease_generation": gen,
            "state": conn.get("control_state") or conn.get("state"),
            "lease_ttl_ms": ttl_ms,
            "granted_operations": granted_ops,
            "observed_at": _iso_utc(conn.get("control_observed_at")),
            "source": conn.get("control_source") or "provider_control",
        }
        if term is not None:
            value["terminal_attached"] = bool(term)
        heads.append(
            {
                "family": "control",
                "session_id": session_id,
                "subject_key": f"connection:{conn_id}:{gen}",
                "source": str(conn.get("control_source") or "provider_control"),
                "source_epoch": gen,
                "evidence_hash": canonical_evidence_hash(value),
                "value_json": canonical_value_json(value),
                "valid_until": _iso_utc(conn.get("control_valid_until")),
                "updated_commit_seq": state_seq,
                "received_at": _iso_utc(conn.get("control_observed_at")),
            }
        )

    if resume_row is not None:
        value = {
            "authority_class": "retained_launch_contract",
            "session_id": session_id,
            "contract_state": resume_row.get("contract_state"),
            "provider": resume_row.get("provider"),
            "provider_session_id": resume_row.get("provider_session_id"),
            "cwd": resume_row.get("cwd"),
            "unavailable_reason": resume_row.get("unavailable_reason"),
            "observed_at": _iso_utc(resume_row.get("observed_at")),
            "valid_until": _iso_utc(resume_row.get("valid_until")),
            "source": resume_row.get("source"),
        }
        heads.append(
            {
                "family": "continuation",
                "session_id": session_id,
                "subject_key": f"resume:{session_id}",
                "source": str(resume_row.get("source") or "managed_resume_contract_scan"),
                "source_epoch": "",
                "evidence_hash": str(resume_row.get("evidence_hash") or canonical_evidence_hash(value)),
                "value_json": canonical_value_json(value),
                "valid_until": _iso_utc(resume_row.get("valid_until")),
                "updated_commit_seq": int(resume_row.get("updated_commit_seq") or 0),
                "received_at": _iso_utc(resume_row.get("updated_at")),
            }
        )

    return heads


def backfill_live_session_state_from_fact_heads(connection: Connection) -> int:
    """Idempotent one-shot backfill from existing fact_heads on first boot."""
    state_table = LiveSessionState.__table__
    resume_table = LiveResumeContract.__table__
    if connection.execute(select(state_table.c.session_id).limit(1)).first() is not None:
        return 0
    if connection.execute(select(resume_table.c.session_id).limit(1)).first() is not None:
        return 0

    head_table = FactHead.__table__
    rows = list(
        connection.execute(
            select(head_table)
            .where(
                head_table.c.family.in_(("activity", "delegation", "delegation_lifecycle", "control", "continuation", "runtime_meta")),
            )
            .order_by(head_table.c.updated_commit_seq.asc())
        ).mappings()
    )
    if not rows:
        return 0

    facts: list[ReducerFact] = []
    received_by_key: dict[tuple[str, str, str, str], datetime] = {}
    max_seq = 0
    now = datetime.now(UTC)
    for row in rows:
        try:
            value = json.loads(row["value_json"])
        except (TypeError, ValueError):
            continue
        if not isinstance(value, dict):
            continue
        seq = int(row["updated_commit_seq"] or 0)
        if seq > max_seq:
            max_seq = seq
        key = (str(row["family"]), str(row["subject_key"]), str(row["source"]), str(row["source_epoch"] or ""))
        row_received = _as_aware_utc(row["received_at"])
        if row_received is not None:
            received_by_key[key] = row_received
        facts.append(
            ReducerFact(
                family=key[0],
                subject_key=key[1],
                source=key[2],
                source_epoch=key[3],
                source_seq=row["source_seq"],
                dedupe_key=str(row["evidence_hash"]),
                evidence_hash=str(row["evidence_hash"]),
                value=value,
                observed_at=_as_aware_utc(row["observed_at"]),
                session_id=str(row["session_id"]) if row["session_id"] else None,
                valid_until=_as_aware_utc(row["valid_until"]),
                raw_locator=row["raw_locator"],
                value_json=str(row["value_json"]),
            )
        )
    if not facts:
        return 0
    written = apply_state_from_facts(
        connection,
        facts,
        received_at=now,
        commit_seq=max_seq,
        received_at_by_fact_key=received_by_key,
    )
    return (
        written.activity_writes
        + written.delegation_writes
        + written.edge_writes
        + written.control_writes
        + written.continuation_writes
        + written.runtime_meta_writes
    )


def read_typed_session_heads(
    connection: Connection,
    *,
    session_id: str,
) -> tuple[int, list[dict[str, Any]]]:
    """Read one session's typed state from the 3 natural-grain tables."""
    commit_seq, grouped = read_typed_sessions_heads(connection, session_ids=[session_id])
    return commit_seq, grouped.get(session_id, [])


def read_typed_sessions_heads(
    connection: Connection,
    *,
    session_ids: Sequence[str],
) -> tuple[int, dict[str, list[dict[str, Any]]]]:
    """Read a batch of sessions' typed state in three indexed queries (zero N+1)."""
    commit_seq = _current_commit_seq(connection)
    unique_ids = sorted({str(sid) for sid in session_ids if sid})
    grouped: dict[str, list[dict[str, Any]]] = {str(sid): [] for sid in session_ids}
    if not unique_ids:
        return commit_seq, grouped

    state_table = LiveSessionState.__table__
    resume_table = LiveResumeContract.__table__
    conn_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__

    states_by_session = {
        str(row["session_id"]): dict(row)
        for row in connection.execute(select(state_table).where(state_table.c.session_id.in_(unique_ids))).mappings()
    }
    resumes_by_session = {
        str(row["session_id"]): dict(row)
        for row in connection.execute(select(resume_table).where(resume_table.c.session_id.in_(unique_ids))).mappings()
    }
    conns_by_session: dict[str, list[dict[str, Any]]] = {}
    for row in connection.execute(
        select(
            conn_table,
            run_table.c.provider.label("provider"),
            thread_table.c.session_id.label("thread_session_id"),
        )
        .select_from(
            conn_table.join(run_table, run_table.c.id == conn_table.c.run_id).join(thread_table, thread_table.c.id == run_table.c.thread_id)
        )
        .where(
            thread_table.c.session_id.in_(unique_ids),
            conn_table.c.released_at.is_(None),
            conn_table.c.control_observed_at.is_not(None),
        )
    ).mappings():
        conns_by_session.setdefault(str(row["thread_session_id"]), []).append(dict(row))

    for sid in unique_ids:
        grouped[sid] = heads_from_typed_state(
            session_id=sid,
            state_row=states_by_session.get(sid),
            connection_rows=conns_by_session.get(sid, ()),
            resume_row=resumes_by_session.get(sid),
        )
    return commit_seq, grouped


def read_typed_control_heads(
    connection: Any,
    *,
    connection_id: str,
    lease_generation: str,
) -> list[dict[str, Any]]:
    """Read exact control observation from live_session_connections for authorization."""
    conn_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    rows = list(
        connection.execute(
            select(
                conn_table,
                run_table.c.provider.label("provider"),
                thread_table.c.session_id.label("thread_session_id"),
            )
            .select_from(
                conn_table.join(run_table, run_table.c.id == conn_table.c.run_id).join(
                    thread_table, thread_table.c.id == run_table.c.thread_id
                )
            )
            .where(
                conn_table.c.adapter_connection_id == connection_id,
                conn_table.c.lease_generation == lease_generation,
                conn_table.c.released_at.is_(None),
                conn_table.c.control_observed_at.is_not(None),
            )
        ).mappings()
    )
    if not rows:
        return []
    session_id = str(rows[0]["thread_session_id"])
    return heads_from_typed_state(session_id=session_id, state_row=None, connection_rows=rows, resume_row=None)


def _shadow_facts_from_heartbeat(*, machine_evidence: dict[str, Any] | None) -> tuple[str, list[ReducerFact]]:
    """Facts for this heartbeat's schema-v3 evidence, or why there are none."""

    evidence = machine_evidence
    if not isinstance(evidence, dict):
        return "no_evidence", []
    if machine_evidence_bytes(evidence) > MAX_MACHINE_EVIDENCE_BYTES:
        return "oversize_evidence", []
    if evidence.get("schema_version") != 3:
        return "unsupported_schema", []
    facts = reducer_facts_from_machine_evidence(evidence)
    if len(facts) > MAX_REDUCER_FACTS:
        raise ValueError(f"shadow reducer batch exceeds {MAX_REDUCER_FACTS} facts")
    return "ready", facts


def prepare_heartbeat_evidence(machine_evidence: dict[str, Any] | None) -> PreparedHeartbeatEvidence:
    try:
        status, facts = _shadow_facts_from_heartbeat(machine_evidence=machine_evidence)
    except (RecursionError, TypeError, ValueError) as exc:
        return PreparedHeartbeatEvidence(status="refused", error=exc)
    return PreparedHeartbeatEvidence(status=status, facts=tuple(facts))


def _prepared_facts(evidence: PreparedHeartbeatEvidence) -> tuple[str, list[ReducerFact]]:
    if evidence.error is not None:
        raise evidence.error
    return evidence.status, list(evidence.facts)


def _apply_exact_run_terminal_evidence(connection: Connection, facts: Sequence[ReducerFact]) -> dict[str, int]:
    """End only the exact durable run named by validated process-exit evidence."""

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    connection_table = LiveSessionConnection.__table__
    counts = {"ended": 0, "already_ended": 0, "unbound": 0}
    for fact in facts:
        if fact.family != "run":
            continue
        value = fact.value
        run_id = str(value.get("run_id") or "")
        session_id = str(value.get("session_id") or "")
        ended_at = fact.observed_at
        if not run_id or not session_id or ended_at is None:
            counts["unbound"] += 1
            continue
        bound = (
            connection.execute(
                select(run_table.c.ended_at, run_table.c.started_at)
                .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
                .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
                .limit(1)
            )
            .mappings()
            .first()
        )
        if bound is None:
            counts["unbound"] += 1
            continue
        if bound["ended_at"] is not None:
            counts["already_ended"] += 1
            continue
        started_at = _as_aware_utc(bound["started_at"])
        terminal_at = max(ended_at, started_at) if started_at is not None else ended_at
        updated = connection.execute(
            update(run_table)
            .where(run_table.c.id == run_id, run_table.c.ended_at.is_(None))
            .values(ended_at=terminal_at, exit_status="process_gone")
        ).rowcount
        if updated != 1:
            counts["already_ended"] += 1
            continue
        connection.execute(
            update(connection_table)
            .where(
                connection_table.c.run_id == run_id,
                connection_table.c.state.in_(("attached", "degraded", "detached")),
            )
            .values(
                state="ended",
                released_at=terminal_at,
                last_health_at=terminal_at,
                can_send_input=0,
                can_interrupt=0,
                can_terminate=0,
                can_tail_output=0,
                can_resume=0,
            )
        )
        counts["ended"] += 1
    return counts


@overload
def _bind_control_evidence_identities(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    device_id: str,
    return_connections: Literal[False] = False,
) -> dict[str, int]: ...


@overload
def _bind_control_evidence_identities(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    device_id: str,
    return_connections: Literal[True],
) -> tuple[dict[str, int], dict[tuple[str, str, str], dict[str, Any]]]: ...


def _bind_control_evidence_identities(
    connection: Connection,
    facts: Sequence[ReducerFact],
    *,
    device_id: str,
    return_connections: bool = False,
) -> dict[str, int] | tuple[dict[str, int], dict[tuple[str, str, str], dict[str, Any]]]:
    """Bind adapter UUIDs to an exact live catalog connection and generation."""

    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    connection_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    counts = {"bound": 0, "matched": 0, "unbound": 0, "mismatched": 0}
    incoming_generations: dict[tuple[str, str, str, str | None], set[tuple[str, str]]] = {}
    for fact in facts:
        if fact.family != "control":
            continue
        value = fact.value
        session_id = str(value.get("session_id") or "").strip()
        run_id = str(value.get("run_id") or "").strip()
        provider = str(value.get("provider") or "").strip().lower()
        connection_id = str(value.get("connection_id") or "").strip()
        generation = str(value.get("lease_generation") or "").strip()
        if session_id and run_id and provider and connection_id and generation:
            contract = contract_for_provider(provider)
            if contract is not None:
                incoming_generations.setdefault(
                    (session_id, run_id, provider, contract.control_plane),
                    set(),
                ).add((connection_id, generation))

    def coordinate_rows(where) -> dict[tuple[str, str], dict[str, Any]]:
        return {
            (str(row["run_id"]), str(row["control_plane"])): dict(row)
            for row in connection.execute(
                select(
                    connection_table.c.id,
                    connection_table.c.run_id,
                    connection_table.c.control_plane,
                    thread_table.c.session_id.label("thread_session_id"),
                    run_table.c.provider,
                    connection_table.c.released_at,
                    connection_table.c.last_health_at,
                    connection_table.c.state,
                    run_table.c.ended_at,
                    connection_table.c.adapter_connection_id,
                    connection_table.c.lease_generation,
                    connection_table.c.control_observed_at,
                    connection_table.c.control_valid_until,
                    connection_table.c.control_evidence_hash,
                )
                .select_from(
                    connection_table.join(run_table, run_table.c.id == connection_table.c.run_id).join(
                        thread_table, thread_table.c.id == run_table.c.thread_id
                    )
                )
                .where(connection_table.c.device_id == device_id, where)
            ).mappings()
        }

    parsed: list[tuple[ReducerFact, str, str, str, str, Any] | None] = []
    for fact in facts:
        if fact.family != "control":
            continue
        value = fact.value
        try:
            adapter_connection_id = str(UUID(str(value.get("connection_id"))))
            lease_generation = str(UUID(str(value.get("lease_generation"))))
            run_id = str(UUID(str(value.get("run_id"))))
            session_id = str(UUID(str(value.get("session_id"))))
        except (TypeError, ValueError):
            parsed.append(None)
            continue
        contract = contract_for_provider(str(value.get("provider") or "").strip().lower())
        if contract is None:
            parsed.append(None)
            continue
        parsed.append((fact, adapter_connection_id, lease_generation, run_id, session_id, contract))
    run_ids = sorted({item[3] for item in parsed if item is not None})
    coordinates = coordinate_rows(connection_table.c.run_id.in_(run_ids)) if run_ids else {}
    for item in parsed:
        if item is None:
            counts["unbound"] += 1
            continue
        fact, adapter_connection_id, lease_generation, run_id, session_id, contract = item
        value = fact.value
        row = coordinates.get((run_id, contract.control_plane))
        if row is not None and row["thread_session_id"] != session_id:
            row = None
        if row is None:
            counts["unbound"] += 1
            continue
        if str(row["provider"] or "").strip().lower() != str(value.get("provider") or "").strip().lower():
            counts["mismatched"] += 1
            continue
        if (
            row["ended_at"] is not None
            or row["released_at"] is not None
            or str(row["state"] or "").strip().lower() in {"released", "ended"}
        ):
            counts["mismatched"] += 1
            continue
        current_adapter = str(row["adapter_connection_id"] or "")
        current_generation = str(row["lease_generation"] or "")
        if current_adapter == adapter_connection_id and current_generation == lease_generation:
            counts["matched"] += 1
            continue
        provider_name = str(value.get("provider") or "").strip().lower()
        safe_rebind = (provider_name == "pi" and current_adapter != adapter_connection_id and current_generation != lease_generation) or (
            provider_name == "omp" and current_generation != lease_generation
        )
        if (current_adapter or current_generation) and not safe_rebind:
            counts["mismatched"] += 1
            continue
        target = (str(session_id), str(run_id), str(value.get("provider") or "").strip().lower(), contract.control_plane)
        if len(incoming_generations.get(target, ())) != 1:
            counts["mismatched"] += 1
            continue
        if current_adapter or current_generation:
            if not current_adapter or not current_generation:
                counts["mismatched"] += 1
                continue
            old_observed_at = _as_aware_utc(row.get("control_observed_at"))
            incoming_observed_at = _as_aware_utc(fact.observed_at)
            if old_observed_at is None or incoming_observed_at is None or incoming_observed_at <= old_observed_at:
                counts["mismatched"] += 1
                continue
        collision = connection.execute(
            select(connection_table.c.id)
            .where(
                connection_table.c.id != row["id"],
                or_(
                    connection_table.c.adapter_connection_id == adapter_connection_id,
                    connection_table.c.lease_generation == lease_generation,
                ),
            )
            .limit(1)
        ).scalar_one_or_none()
        if collision is not None:
            counts["mismatched"] += 1
            continue
        updated = connection.execute(
            update(connection_table)
            .where(
                connection_table.c.id == row["id"],
                connection_table.c.adapter_connection_id == row["adapter_connection_id"],
                connection_table.c.lease_generation == row["lease_generation"],
            )
            .values(
                adapter_connection_id=adapter_connection_id,
                lease_generation=lease_generation,
            )
        ).rowcount
        coordinates.pop((run_id, contract.control_plane), None)
        coordinates.update(coordinate_rows(connection_table.c.id == row["id"]))
        if updated == 1:
            counts["bound"] += 1
        else:
            counts["mismatched"] += 1
    if return_connections:
        by_coord = {
            (str(row["run_id"]), str(row["adapter_connection_id"] or ""), str(row["lease_generation"] or "")): row
            for row in coordinates.values()
            if row.get("released_at") is None and row.get("adapter_connection_id") and row.get("lease_generation")
        }
        return counts, by_coord
    return counts


def _apply_shadow_reducer(
    connection: Connection,
    *,
    heartbeat: dict[str, Any],
    evidence: PreparedHeartbeatEvidence,
    received_at: datetime,
    commit_seq: int,
) -> dict[str, Any]:
    """Apply validated schema-v3 heartbeat evidence directly to typed live state."""

    from zerg.catalogd.store_mixins._common import _StageTimer

    timer = _StageTimer("shadow_reducer")
    try:
        with connection.begin_nested():
            evidence_status, facts = _prepared_facts(evidence)
            if evidence_status != "ready":
                return {"status": evidence_status}
            timer.mark("extract_facts")
            served_facts = [fact for fact in facts if fact.family in _SERVED_HEARTBEAT_FACT_FAMILIES]
            identity_binding, prefetched_connections = _bind_control_evidence_identities(
                connection,
                facts,
                device_id=str(heartbeat["device_id"]),
                return_connections=True,
            )
            timer.mark("bind_identities")
            run_terminal = _apply_exact_run_terminal_evidence(connection, facts)
            timer.mark("run_terminal")
            written = apply_state_from_facts(
                connection,
                served_facts,
                received_at=received_at,
                commit_seq=commit_seq,
                prefetched_connections=prefetched_connections,
            )
            timer.mark("state_writer")
            timer.log_if_slow()
            return {
                "status": "applied",
                "changed_heads": written.changed_heads,
                "changed_session_ids": sorted(written.changed_sessions),
                "duplicates": written.duplicates,
                "coalesced_renewals": written.continuation_coalesced,
                "stale": written.stale,
                "conflicts": written.conflicts,
                "identity_binding": identity_binding,
                "run_terminal": run_terminal,
            }
    except (DBAPIError, SQLAlchemyError):
        raise
    except (RecursionError, TypeError, ValueError) as exc:
        logger.warning(
            "catalogd refused heartbeat evidence device=%s reason=%s",
            heartbeat.get("device_id"),
            str(exc).splitlines()[0][:200] if str(exc) else type(exc).__name__,
        )
        return {"status": "failed", "reason": "invalid_evidence"}


__all__ = [
    "MAX_DELEGATION_VALUE_JSON_BYTES",
    "MAX_HEADS_PER_FAMILY",
    "MAX_RAW_LOCATOR_BYTES",
    "MAX_REDUCER_FACTS",
    "MAX_VALUE_JSON_BYTES",
    "PreparedHeartbeatEvidence",
    "ReducerFact",
    "StateWriteResult",
    "_advance_commit_seq",
    "_apply_exact_run_terminal_evidence",
    "_apply_shadow_reducer",
    "_bind_control_evidence_identities",
    "_current_commit_seq",
    "_prepared_facts",
    "_shadow_facts_from_heartbeat",
    "apply_state_from_facts",
    "backfill_live_session_state_from_fact_heads",
    "heads_from_typed_state",
    "prepare_heartbeat_evidence",
    "read_typed_control_heads",
    "read_typed_session_heads",
    "read_typed_sessions_heads",
    "reducer_facts_from_machine_evidence",
]
