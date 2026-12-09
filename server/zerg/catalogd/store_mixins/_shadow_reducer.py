"""Heartbeat shadow fact reduction, control evidence identity binding, and shadow parity helpers."""

from __future__ import annotations

import hashlib
import json
import logging
import os
from dataclasses import dataclass
from datetime import datetime
from typing import Any
from uuid import UUID

from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import tuple_
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert
from sqlalchemy.exc import DBAPIError
from sqlalchemy.exc import SQLAlchemyError

from zerg.catalogd.fact_reducer import MAX_REDUCER_FACTS
from zerg.catalogd.fact_reducer import ReducerFact
from zerg.catalogd.fact_reducer import coalesce_renewals
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise
from zerg.catalogd.fact_reducer import reducer_facts_from_machine_evidence
from zerg.catalogd.models import FactHead
from zerg.catalogd.models import FactParityDelta
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.store_mixins._common import _MAX_PARITY_DELTAS
from zerg.catalogd.store_mixins._common import _SHADOW_PARITY_ENV
from zerg.catalogd.store_mixins._common import _TRUTHY_ENV
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _StageTimer
from zerg.machine_evidence import MAX_MACHINE_EVIDENCE_BYTES
from zerg.machine_evidence import machine_evidence_bytes
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread

# Heartbeat families that are actually read on served state paths.
# `run` terminal facts are still validated and acted on by
# `_apply_exact_run_terminal_evidence`; `process`, `transcript`, and
# `readiness` are never read on any served path and no longer occupy
# fact_heads/fact_receipts or the global 2,048-head prune pools.
_SERVED_HEARTBEAT_FACT_FAMILIES = frozenset({"activity", "control", "continuation"})


@dataclass(frozen=True, slots=True)
class PreparedHeartbeatEvidence:
    """One heartbeat's evidence, validated and reduced to facts before the writer.

    Extraction checks every fact's identity and canonical hash, which is pure
    CPU (~5 ms for a 181-fact heartbeat) and needs no catalog state, so it
    used to be the largest piece of the writer's hold that had nothing to do
    with the database. catalogd prepares it on another thread and hands the
    writer the result. A refusal is kept as the exception so the writer
    handles it exactly where and how it did when it extracted inline.
    """

    status: str
    facts: tuple[ReducerFact, ...] = ()
    error: Exception | None = None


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


def _apply_shadow_reducer(
    connection,
    *,
    heartbeat: dict[str, Any],
    evidence: PreparedHeartbeatEvidence,
    received_at: datetime,
    commit_seq: int,
) -> dict[str, Any]:
    """Reduce retained schema-v3 evidence without affecting legacy heartbeat writes."""

    timer = _StageTimer("shadow_reducer")
    try:
        with connection.begin_nested():
            evidence_status, facts = _prepared_facts(evidence)
            if evidence_status != "ready":
                return {"status": evidence_status}
            timer.mark("extract_facts")
            served_facts = [fact for fact in facts if fact.family in _SERVED_HEARTBEAT_FACT_FAMILIES]
            reducer_facts, coalesced = coalesce_renewals(connection, served_facts)
            timer.mark("coalesce_renewals")
            reduced = reduce_fact_batch_setwise(
                connection,
                reducer_facts,
                received_at=received_at,
                commit_seq_override=commit_seq,
            )
            timer.mark("reduce")
            # The reducer was one of three per-fact loops in this transaction.
            # Timing the other two separately answers whether they matter at
            # production fact mixes, rather than assuming they do.
            identity_binding, prefetched_connections = _bind_control_evidence_identities(
                connection,
                facts,
                device_id=str(heartbeat["device_id"]),
                return_connections=True,
            )
            timer.mark("bind_identities")
            run_terminal = _apply_exact_run_terminal_evidence(connection, facts)
            timer.mark("run_terminal")
            apply_state_from_facts(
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
                "changed_heads": reduced.changed_heads,
                "changed_session_ids": sorted(reduced.changed_session_ids),
                "duplicates": reduced.duplicates,
                "coalesced_renewals": coalesced,
                "stale": reduced.stale,
                "conflicts": reduced.conflicts,
                "identity_binding": identity_binding,
                "run_terminal": run_terminal,
            }
    except (DBAPIError, SQLAlchemyError):
        # A database failure here must abort the whole observation, not just its
        # savepoint. This used to swallow the error and let the heartbeat, the
        # lease reconciliation and a failure receipt commit without it -- which
        # was defensible while fact heads were diagnostic. They are served now
        # (`live_catalog_timeline` raises without them), so committing the
        # heartbeat while its reduction rolled back leaves served state diverged
        # from the evidence that produced it, silently and durably.
        raise
    except (RecursionError, TypeError, ValueError) as exc:
        # Malformed external evidence is different in kind: the machine sent
        # something unusable, the database is fine, and refusing the whole
        # heartbeat would let one bad payload block a machine's liveness. Reject
        # the evidence, keep the heartbeat. The route admits evidence fact by
        # fact first, so reaching this means the two validators disagree: name
        # why, or the next one is as invisible as 2026-11-17's.
        logging.getLogger(__name__).warning(
            "catalogd refused heartbeat evidence device=%s reason=%s",
            heartbeat.get("device_id"),
            str(exc).splitlines()[0][:200] if str(exc) else type(exc).__name__,
        )
        return {"status": "failed", "reason": "invalid_evidence"}


def _apply_exact_run_terminal_evidence(connection, facts) -> dict[str, int]:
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


def _bind_control_evidence_identities(
    connection,
    facts,
    *,
    device_id: str,
    return_connections: bool = False,
) -> dict[str, int] | tuple[dict[str, int], dict[tuple[str, str, str], dict[str, Any]]]:
    """Bind adapter UUIDs to an exact live catalog connection and generation.

    A control coordinate is usable only while its exact durable run is open and
    its exact connection has not been released. This is the fencing invariant:
    late evidence may remain auditable in the reducer, but it must never bind a
    released coordinate or replace authority belonging to a newer run.
    """

    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    connection_table = LiveSessionConnection.__table__
    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    counts = {"bound": 0, "matched": 0, "unbound": 0, "mismatched": 0}
    incoming_generations: dict[tuple[str, str, str, str], set[tuple[str, str]]] = {}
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

    # Every control fact's coordinate is read in one statement. It was one
    # SELECT per fact, and a hook scan restates ~70 control facts a minute
    # whether or not anything moved: that loop was the largest stage of a
    # heartbeat that changed nothing (bench_heartbeat_apply.py). (run_id,
    # control_plane) is unique, so a run id selects at most one row per plane
    # and the per-fact predicate becomes a dict lookup plus the session check.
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
        # Binding is an authority transition, not historical bookkeeping.
        # Once either side of the exact coordinate is terminal, late evidence
        # must not populate it (or make it eligible to compete with a newer
        # run). Keep the fact itself for audit/reducer diagnostics; only the
        # durable identity binding is fenced here.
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
            old_subject = f"connection:{current_adapter}:{current_generation}"
            old_observations = list(
                connection.execute(
                    select(FactHead.observed_at).where(
                        FactHead.family == "control",
                        FactHead.subject_key == old_subject,
                        FactHead.session_id == session_id,
                    )
                ).scalars()
            )
            old_observed_at = max(
                (_as_aware_utc(value) for value in old_observations if _as_aware_utc(value) is not None),
                default=None,
            )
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
        # A later fact for the same coordinate must see this write, as it did
        # when every fact re-read its row.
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


def _apply_shadow_parity(
    connection,
    *,
    heartbeat: dict[str, Any],
    evidence: PreparedHeartbeatEvidence,
    managed_leases_present: bool,
    received_at: datetime,
    commit_seq: int,
    known_delta_count: int | None,
) -> tuple[dict[str, Any], int | None]:
    """Persist bounded candidate-level deltas without creating served state."""

    original_delta_count = known_delta_count
    if os.getenv(_SHADOW_PARITY_ENV, "").strip().lower() not in _TRUTHY_ENV:
        return {"status": "disabled"}, known_delta_count
    if not managed_leases_present:
        return {"status": "legacy_unavailable"}, known_delta_count
    try:
        with connection.begin_nested():
            evidence_status, facts = _prepared_facts(evidence)
            if evidence_status != "ready":
                return {"status": evidence_status}, known_delta_count
            candidates = {
                (fact.family, fact.subject_key, fact.source, fact.source_epoch): fact for fact in facts if fact.family == "control"
            }
            unsupported_families = [
                {"family": family, "reason": "canonical_projector_unavailable"}
                for family in sorted({fact.family for fact in facts if fact.family != "control"})
            ]
            # A heartbeat already bounds its facts to MAX_REDUCER_FACTS. Read
            # their heads and legacy leases set-wise instead of holding the
            # single writer through two SELECTs per control candidate.
            heads = {}
            if candidates:
                heads = {
                    (row["family"], row["subject_key"], row["source"], row["source_epoch"]): row
                    for row in connection.execute(
                        select(FactHead.__table__).where(
                            FactHead.family == "control",
                            tuple_(FactHead.subject_key, FactHead.source, FactHead.source_epoch).in_([key[1:] for key in candidates]),
                        )
                    ).mappings()
                }
            shadow_values = {}
            legacy_keys = set()
            for key, head in heads.items():
                value = json.loads(str(head["value_json"]))
                if not isinstance(value, dict):
                    raise ValueError("shadow fact head value must be an object")
                shadow_values[key] = value
                legacy_keys.add((str(value.get("session_id") or ""), str(value.get("provider") or "").strip().lower()))
            legacy_rows = {}
            if legacy_keys:
                for row in connection.execute(
                    select(LiveControlLease.__table__).where(
                        LiveControlLease.device_id == str(heartbeat["device_id"]).strip(),
                        tuple_(LiveControlLease.session_id, LiveControlLease.provider).in_(legacy_keys),
                    )
                ).mappings():
                    legacy_rows.setdefault((row["session_id"], row["provider"]), row)
            compared_axes = deltas = missing_heads = 0
            for fact in (candidates[key] for key in sorted(candidates)):
                key = (fact.family, fact.subject_key, fact.source, fact.source_epoch)
                head = heads.get(key)
                if head is None:
                    missing_heads += 1
                    continue
                shadow_value = shadow_values[key]
                session_id = str(shadow_value.get("session_id") or "")
                provider = str(shadow_value.get("provider") or "").strip().lower()
                legacy = legacy_rows.get((session_id, provider))
                if legacy is None:
                    compared_axes += 1
                    deltas += _record_shadow_parity_delta(
                        connection,
                        fact=fact,
                        head_hash=str(head["evidence_hash"]),
                        axis="managed_lease",
                        legacy_value=None,
                        reason="legacy_missing",
                        received_at=received_at,
                        commit_seq=commit_seq,
                    )
                    continue
                legacy_payload = json.loads(str(legacy["payload_json"] or "{}"))
                if not isinstance(legacy_payload, dict):
                    raise ValueError("legacy control lease payload must be an object")
                axes = (
                    ("state", legacy["state"], "state"),
                    ("bridge_status", legacy_payload.get("bridge_status"), "bridge_status"),
                    (
                        "thread_subscription_status",
                        legacy_payload.get("thread_subscription_status"),
                        "thread_subscription_status",
                    ),
                )
                for legacy_axis, legacy_value, shadow_axis in axes:
                    compared_axes += 1
                    legacy_value = _normalized_parity_axis(legacy_axis, legacy_value)
                    shadow_axis_value = _normalized_parity_axis(legacy_axis, shadow_value.get(shadow_axis))
                    if legacy_value == shadow_axis_value:
                        continue
                    deltas += _record_shadow_parity_delta(
                        connection,
                        fact=fact,
                        head_hash=str(head["evidence_hash"]),
                        axis=legacy_axis,
                        legacy_value=legacy_value,
                        reason="value_mismatch",
                        received_at=received_at,
                        commit_seq=commit_seq,
                    )
            if deltas:
                if known_delta_count is None:
                    known_delta_count = int(connection.execute(select(func.count()).select_from(FactParityDelta.__table__)).scalar_one())
                else:
                    known_delta_count += deltas
                if known_delta_count > _MAX_PARITY_DELTAS:
                    known_delta_count = _prune_shadow_parity_deltas(connection, known_delta_count=known_delta_count)
            return (
                {
                    "status": "compared",
                    "compared_axes": compared_axes,
                    "deltas": deltas,
                    "missing_heads": missing_heads,
                    "unsupported_families": unsupported_families,
                },
                known_delta_count,
            )
    except DBAPIError as exc:
        if exc.connection_invalidated or connection.invalidated:
            raise
        return {"status": "failed", "reason": "database_error"}, original_delta_count
    except SQLAlchemyError:
        if connection.invalidated:
            raise
        return {"status": "failed", "reason": "database_error"}, original_delta_count
    except (RecursionError, TypeError, ValueError):
        return {"status": "failed", "reason": "invalid_evidence"}, original_delta_count


def _shadow_facts_from_heartbeat(
    *,
    machine_evidence: dict[str, Any] | None,
):
    """Facts for this heartbeat's schema-v3 evidence, or why there are none.

    Evidence arrives as its own argument. It used to ride the stamp's
    ``raw_json``, which is a size-capped forensic copy of the payload, so a
    machine whose evidence grew past the cap had every heartbeat refused --
    liveness died with the evidence it carried.
    """

    evidence = machine_evidence
    if not isinstance(evidence, dict):
        return "no_evidence", []
    # The Runtime Host drops oversize evidence before it reaches the wire; this
    # repeats the bound for anyone calling the RPC directly, and reports it as
    # evidence state rather than refusing the heartbeat.
    if machine_evidence_bytes(evidence) > MAX_MACHINE_EVIDENCE_BYTES:
        return "oversize_evidence", []
    if evidence.get("schema_version") != 3:
        return "unsupported_schema", []
    facts = reducer_facts_from_machine_evidence(evidence)
    if len(facts) > MAX_REDUCER_FACTS:
        raise ValueError(f"shadow reducer batch exceeds {MAX_REDUCER_FACTS} facts")
    return "ready", facts


def _record_shadow_parity_delta(
    connection,
    *,
    fact,
    head_hash: str,
    axis: str,
    legacy_value: object,
    reason: str,
    received_at: datetime,
    commit_seq: int,
) -> int:
    legacy_fingerprint = hashlib.sha256(
        json.dumps(
            {"axis": axis, "value": legacy_value},
            sort_keys=True,
            separators=(",", ":"),
            default=str,
        ).encode()
    ).hexdigest()
    delta_key = hashlib.sha256(
        "\0".join(
            (
                fact.family,
                fact.subject_key,
                fact.source,
                fact.source_epoch,
                axis,
                reason,
                legacy_fingerprint,
                head_hash,
            )
        ).encode()
    ).hexdigest()
    table = FactParityDelta.__table__
    inserted = connection.execute(
        sqlite_insert(table)
        .values(
            delta_key=delta_key,
            family=fact.family,
            subject_key=fact.subject_key,
            source=fact.source,
            source_epoch=fact.source_epoch,
            axis=axis,
            reason=reason,
            legacy_fingerprint=legacy_fingerprint,
            shadow_head_hash=head_hash,
            detected_at=received_at,
            commit_seq=commit_seq,
        )
        .on_conflict_do_nothing(index_elements=[table.c.delta_key])
        .returning(table.c.delta_key)
    ).scalar_one_or_none()
    return 1 if inserted is not None else 0


def _prune_shadow_parity_deltas(connection, *, known_delta_count: int) -> int:
    table = FactParityDelta.__table__
    if known_delta_count <= _MAX_PARITY_DELTAS:
        return known_delta_count
    keep = select(table.c.delta_key).order_by(table.c.commit_seq.desc(), table.c.delta_key).limit(_MAX_PARITY_DELTAS)
    connection.execute(delete(table).where(table.c.delta_key.not_in(keep)))
    return _MAX_PARITY_DELTAS


def _normalized_parity_axis(axis: str, value: object) -> str | None:
    if value is None:
        return None
    normalized = str(value).strip()
    if not normalized:
        return None
    return normalized.lower() if axis == "state" else normalized
