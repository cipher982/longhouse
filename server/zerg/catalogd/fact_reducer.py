"""Bounded reducer for independent machine-evidence fact families.

Fact heads are served. `live_catalog_timeline` raises `invalid_catalog_snapshot`
without them on both the timeline and session-detail paths, so reduction has to
commit with the heartbeat that produced it.

This was a shadow of the legacy projection once, and the word outlived the
cutover. It was load-bearing enough that a design review read "shadow", concluded
the output was diagnostic and unread, and proposed moving reduction off the
interactive write path -- which would have broken session detail. A symbol search
could not have corrected that: the timeline consumes these rows as the string key
"heads" out of an RPC payload.
"""

from __future__ import annotations

import hashlib
import json
import logging
import os
import re
import time
from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field
from datetime import UTC
from datetime import datetime
from typing import Any

from sqlalchemy import Connection
from sqlalchemy import String
from sqlalchemy import and_
from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy import tuple_
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert

from zerg.catalogd.models import FactConflict
from zerg.catalogd.models import FactHead
from zerg.catalogd.models import FactReceipt
from zerg.catalogd.schema import catalog_meta
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import canonical_value_json
from zerg.machine_evidence import validate_machine_evidence_identities

MAX_REDUCER_FACTS = 256
_REDUCER_SLOW_MS = float(os.getenv("CATALOGD_REDUCER_SLOW_MS", "100"))
MAX_VALUE_JSON_BYTES = 4 * 1024
# Named registries are collections, not scalar activity/control facts.
MAX_DELEGATION_VALUE_JSON_BYTES = 256 * 1024
MAX_RAW_LOCATOR_BYTES = 1024
MAX_RECEIPTS_PER_CANDIDATE = 16
MAX_CONFLICTS_PER_CANDIDATE = 8
MAX_HEADS_PER_FAMILY = 2_048
_SHA256_RE = re.compile(r"^[0-9a-f]{64}$")
# Run-bound state families whose subject_key is always ``run:<run_id>`` and
# whose projector only ever consumes the session's current/latest run.
_RUN_SCOPED_STATE_HEAD_FAMILIES = frozenset({"activity", "delegation"})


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
    #: canonical_value_json(value) when whoever built the fact already had it
    #: (machine-evidence extraction computes it to check evidence_hash).
    #: Canonicalization is the reducer's largest CPU cost and it ran three
    #: more times per fact inside the writer; None means compute it here.
    value_json: str | None = field(default=None, compare=False, repr=False)


@dataclass(frozen=True, slots=True)
class ReducerResult:
    commit_seq: int
    changed_heads: int
    duplicates: int
    stale: int
    conflicts: int
    #: Sessions one of whose heads this batch replaced. Whoever applied the
    #: batch wakes those sessions' viewers: a served state label is computed
    #: from the heads, so a head that changes without a wake leaves every open
    #: page on the previous label until something unrelated refreshes it.
    changed_session_ids: frozenset[str] = frozenset()


def reducer_facts_from_machine_evidence(evidence: object) -> list[ReducerFact]:
    """Validate and extract the bounded reducer-eligible subset of schema v3."""

    if not isinstance(evidence, dict) or evidence.get("schema_version") != 3:
        return []

    facts: list[ReducerFact] = []
    for identity in validate_machine_evidence_identities(evidence):
        value = identity.value
        observed_at = _parse_wire_datetime(value.get("observed_at"), "observed_at")
        valid_until = _parse_wire_datetime(value.get("valid_until"), "valid_until", nullable=True)
        raw_locator = value.get("raw_locator")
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


def reduce_fact_batch(
    connection: Connection,
    facts: list[ReducerFact],
    *,
    received_at: datetime,
    commit_seq_override: int | None = None,
) -> ReducerResult:
    """Reduce one validated batch inside the caller's catalog transaction."""

    if len(facts) > MAX_REDUCER_FACTS:
        raise ValueError(f"reducer batch exceeds {MAX_REDUCER_FACTS} facts")
    received_at = _aware(received_at, "received_at")
    prepared, batch_duplicates, batch_conflicts = _prepare_batch(facts)
    current_commit = _current_commit_seq(connection)
    if commit_seq_override is not None and commit_seq_override != current_commit:
        raise ValueError("reducer commit_seq_override must equal the current catalog commit")
    allocated_commit: int | None = None
    changed_heads = stale = conflicts = 0
    changed_session_ids: set[str] = set()
    duplicates = batch_duplicates
    touched_candidates: dict[tuple[str, str, str, str], ReducerFact] = {}

    def commit_seq() -> int:
        nonlocal allocated_commit
        if allocated_commit is None:
            allocated_commit = commit_seq_override if commit_seq_override is not None else _advance_commit_seq(connection, received_at)
        return allocated_commit

    for fact, value_json in prepared:
        receipts = FactReceipt.__table__
        heads = FactHead.__table__
        receipt_candidate = _candidate_predicates(fact, receipts)
        head_candidate = _candidate_predicates(fact, heads)
        position_key = _position_key(fact)
        ordering_mode = _ordering_mode(fact)

        dedupe_receipt = connection.execute(
            select(receipts.c.evidence_hash).where(*receipt_candidate, receipts.c.dedupe_key == fact.dedupe_key)
        ).scalar_one_or_none()
        if dedupe_receipt is not None:
            if str(dedupe_receipt) == fact.evidence_hash:
                duplicates += 1
            else:
                conflicts += _record_conflict(
                    connection,
                    fact=fact,
                    existing_hash=str(dedupe_receipt),
                    position_key=position_key,
                    conflict_kind="dedupe_key_reuse",
                    at=received_at,
                    commit_seq=commit_seq,
                )
                touched_candidates[_candidate_key(fact)] = fact
            continue

        position_hash = connection.execute(
            select(receipts.c.evidence_hash).where(*receipt_candidate, receipts.c.position_key == position_key)
        ).scalar_one_or_none()
        if position_hash is not None:
            if str(position_hash) == fact.evidence_hash:
                duplicates += 1
            else:
                conflicts += _record_conflict(
                    connection,
                    fact=fact,
                    existing_hash=str(position_hash),
                    position_key=position_key,
                    conflict_kind="source_position_reuse",
                    at=received_at,
                    commit_seq=commit_seq,
                )
                touched_candidates[_candidate_key(fact)] = fact
            continue

        head = connection.execute(select(heads).where(*head_candidate)).mappings().first()
        if head is not None:
            if str(head["ordering_mode"]) != ordering_mode:
                conflicts += _record_conflict(
                    connection,
                    fact=fact,
                    existing_hash=str(head["evidence_hash"]),
                    position_key=position_key,
                    conflict_kind="ordering_mode_change",
                    at=received_at,
                    commit_seq=commit_seq,
                )
                touched_candidates[_candidate_key(fact)] = fact
                continue
            if ordering_mode == "sequenced":
                head_seq = int(head["source_seq"])
                assert fact.source_seq is not None
                if int(fact.source_seq) < int(head_seq):
                    stale += 1
                    continue
                if int(fact.source_seq) == int(head_seq):
                    if str(head["evidence_hash"]) == fact.evidence_hash:
                        duplicates += 1
                    else:
                        conflicts += _record_conflict(
                            connection,
                            fact=fact,
                            existing_hash=str(head["evidence_hash"]),
                            position_key=position_key,
                            conflict_kind="head_position_reuse",
                            at=received_at,
                            commit_seq=commit_seq,
                        )
                        touched_candidates[_candidate_key(fact)] = fact
                    continue
            else:
                head_observed = _sqlite_datetime(head["observed_at"])
                assert fact.observed_at is not None
                if head_observed is not None and fact.observed_at < head_observed:
                    stale += 1
                    continue
                if head_observed is not None and fact.observed_at == head_observed:
                    if str(head["evidence_hash"]) == fact.evidence_hash:
                        duplicates += 1
                    else:
                        conflicts += _record_conflict(
                            connection,
                            fact=fact,
                            existing_hash=str(head["evidence_hash"]),
                            position_key=position_key,
                            conflict_kind="head_position_reuse",
                            at=received_at,
                            commit_seq=commit_seq,
                        )
                        touched_candidates[_candidate_key(fact)] = fact
                    continue

        seq = commit_seq()
        values = {
            "session_id": fact.session_id,
            "ordering_mode": ordering_mode,
            "source_seq": fact.source_seq,
            "evidence_hash": fact.evidence_hash,
            "observed_at": fact.observed_at,
            "valid_until": fact.valid_until,
            "value_json": value_json,
            "raw_locator": fact.raw_locator,
            "updated_commit_seq": seq,
            "received_at": received_at,
        }
        connection.execute(
            sqlite_insert(heads)
            .values(
                family=fact.family,
                subject_key=fact.subject_key,
                source=fact.source,
                source_epoch=fact.source_epoch,
                **values,
            )
            .on_conflict_do_update(
                index_elements=[heads.c.family, heads.c.subject_key, heads.c.source, heads.c.source_epoch],
                set_=values,
            )
        )
        connection.execute(
            receipts.insert().values(
                family=fact.family,
                subject_key=fact.subject_key,
                source=fact.source,
                source_epoch=fact.source_epoch,
                position_key=position_key,
                source_seq=fact.source_seq,
                dedupe_key=fact.dedupe_key,
                evidence_hash=fact.evidence_hash,
                received_at=received_at,
                commit_seq=seq,
            )
        )
        touched_candidates[_candidate_key(fact)] = fact
        changed_heads += 1
        if fact.session_id:
            changed_session_ids.add(str(fact.session_id))

    for winner, incoming in batch_conflicts:
        conflicts += _record_conflict(
            connection,
            fact=incoming,
            existing_hash=winner.evidence_hash,
            position_key=_position_key(incoming),
            conflict_kind="same_batch_position_reuse",
            at=received_at,
            commit_seq=commit_seq,
        )
        touched_candidates[_candidate_key(incoming)] = incoming

    for fact in touched_candidates.values():
        _prune_candidate_rows(
            connection,
            FactReceipt.__table__,
            _candidate_predicates(fact, FactReceipt.__table__),
            MAX_RECEIPTS_PER_CANDIDATE,
        )
        _prune_candidate_rows(
            connection,
            FactConflict.__table__,
            _candidate_predicates(fact, FactConflict.__table__),
            MAX_CONFLICTS_PER_CANDIDATE,
        )
    for family in sorted({fact.family for fact in touched_candidates.values()}):
        _prune_fact_family(connection, family)

    final_commit = allocated_commit if allocated_commit is not None else current_commit
    if facts:
        try:
            from zerg.catalogd.state_writer import apply_state_from_facts

            with connection.begin_nested():
                apply_state_from_facts(connection, facts, received_at=received_at, commit_seq=final_commit)
        except Exception:
            pass

    return ReducerResult(
        commit_seq=final_commit,
        changed_heads=changed_heads,
        duplicates=duplicates,
        stale=stale,
        conflicts=conflicts,
        changed_session_ids=frozenset(changed_session_ids),
    )


def _prepare_batch(
    facts: list[ReducerFact],
) -> tuple[list[tuple[ReducerFact, str]], int, list[tuple[ReducerFact, ReducerFact]]]:
    """Canonicalize batch order and retain typed same-position conflicts."""

    grouped: dict[tuple[str, str, str, str, str], dict[str, ReducerFact]] = {}
    value_json_by_fact: dict[int, str] = {}
    duplicates = 0
    for fact in facts:
        value_json_by_fact[id(fact)] = _validated_value_json(fact)
        key = (*_candidate_key(fact), _position_key(fact))
        values = grouped.setdefault(key, {})
        if fact.evidence_hash in values:
            duplicates += 1
        else:
            values[fact.evidence_hash] = fact
    prepared = []
    conflicts = []
    for key in sorted(grouped):
        ordered = [fact for _hash, fact in sorted(grouped[key].items())]
        winner = ordered[0]
        prepared.append((winner, value_json_by_fact[id(winner)]))
        conflicts.extend((winner, incoming) for incoming in ordered[1:])
    return prepared, duplicates, conflicts


def read_fact_heads(connection: Connection, *, family: str, subject_key: str) -> tuple[int, list[dict[str, Any]]]:
    """Read one coherent candidate set at the transaction's catalog snapshot."""

    commit_seq = _current_commit_seq(connection)
    rows = connection.execute(
        select(FactHead.__table__)
        .where(FactHead.family == family, FactHead.subject_key == subject_key)
        .order_by(FactHead.source, FactHead.source_epoch)
    ).mappings()
    return commit_seq, [dict(row) for row in rows]


def read_session_fact_heads(connection: Connection, *, session_id: str) -> tuple[int, list[dict[str, Any]]]:
    """Read all bounded candidates for one session at one catalog snapshot."""

    if not session_id or len(session_id) > 255:
        raise ValueError("session_id is missing or too long")
    commit_seq = _current_commit_seq(connection)
    rows = connection.execute(select(FactHead.__table__).where(FactHead.session_id == session_id)).mappings()
    return commit_seq, [dict(row) for row in rows]


def read_bounded_session_fact_heads(
    connection: Connection,
    *,
    session_id: str,
    families: tuple[str, ...],
    limit: int,
    latest_run_id: str | None = None,
) -> tuple[int, list[dict[str, Any]], bool]:
    """Read a bounded, recent subset for state projection.

    When ``latest_run_id`` is provided, run-bound families (``activity`` and
    ``delegation``, whose subject_key is always ``run:<run_id>``) are scoped
    to that run so historical Console turns cannot overflow the per-session
    head bound and erase live state.
    """

    if not session_id or len(session_id) > 255:
        raise ValueError("session_id is missing or too long")
    if not families or limit <= 0:
        raise ValueError("fact head families and limit are required")
    commit_seq = _current_commit_seq(connection)
    run_id = str(latest_run_id or "").strip() or None
    run_scoped = tuple(family for family in families if family in _RUN_SCOPED_STATE_HEAD_FAMILIES)
    unscoped = tuple(family for family in families if family not in _RUN_SCOPED_STATE_HEAD_FAMILIES)
    if run_id is not None and run_scoped:
        run_predicate = and_(FactHead.family.in_(run_scoped), FactHead.subject_key == f"run:{run_id}")
        family_predicate = or_(run_predicate, FactHead.family.in_(unscoped)) if unscoped else run_predicate
    else:
        family_predicate = FactHead.family.in_(families)
    rows = list(
        connection.execute(
            select(FactHead.__table__)
            .where(FactHead.session_id == session_id, family_predicate)
            .order_by(
                FactHead.updated_commit_seq.desc(),
                FactHead.family.asc(),
                FactHead.subject_key.asc(),
                FactHead.source.asc(),
                FactHead.source_epoch.asc(),
            )
            .limit(limit + 1)
        ).mappings()
    )
    return commit_seq, [dict(row) for row in rows[:limit]], len(rows) > limit


def read_bounded_sessions_fact_heads(
    connection: Connection,
    *,
    session_ids: list[str],
    families: tuple[str, ...],
    limit_per_session: int,
    latest_run_by_session: Mapping[str, str | None] | None = None,
) -> tuple[int, dict[str, list[dict[str, Any]]], set[str]]:
    """Read one bounded page of session heads without an N+1 query loop."""

    if len(session_ids) > 200 or any(not session_id or len(session_id) > 255 for session_id in session_ids):
        raise ValueError("session_ids must contain at most 200 bounded identifiers")
    if not families or limit_per_session <= 0:
        raise ValueError("fact head families and limit_per_session are required")
    commit_seq = _current_commit_seq(connection)
    grouped = {session_id: [] for session_id in session_ids}
    truncated: set[str] = set()
    if not session_ids:
        return commit_seq, grouped, truncated

    run_scoped = tuple(family for family in families if family in _RUN_SCOPED_STATE_HEAD_FAMILIES)
    unscoped = tuple(family for family in families if family not in _RUN_SCOPED_STATE_HEAD_FAMILIES)
    scoped_runs: dict[str, str] = {}
    if latest_run_by_session and run_scoped:
        for session_id in session_ids:
            run_id = str(latest_run_by_session.get(session_id) or "").strip()
            if run_id:
                scoped_runs[session_id] = f"run:{run_id}"

    if not scoped_runs:
        rows = connection.execute(
            select(FactHead.__table__)
            .where(FactHead.session_id.in_(session_ids), FactHead.family.in_(families))
            .order_by(
                FactHead.session_id.asc(),
                FactHead.updated_commit_seq.desc(),
                FactHead.family.asc(),
                FactHead.subject_key.asc(),
                FactHead.source.asc(),
                FactHead.source_epoch.asc(),
            )
        ).mappings()
        for row in rows:
            session_id = str(row["session_id"])
            heads = grouped[session_id]
            if len(heads) < limit_per_session:
                heads.append(dict(row))
            else:
                truncated.add(session_id)
        return commit_seq, grouped, truncated

    raw_by_session: dict[str, list[dict[str, Any]]] = {session_id: [] for session_id in session_ids}
    scoped_ids = list(scoped_runs)
    scoped_subjects = sorted(set(scoped_runs.values()))
    for row in connection.execute(
        select(FactHead.__table__).where(
            FactHead.session_id.in_(scoped_ids),
            FactHead.family.in_(run_scoped),
            FactHead.subject_key.in_(scoped_subjects),
        )
    ).mappings():
        session_id = str(row["session_id"])
        if row["subject_key"] == scoped_runs.get(session_id):
            raw_by_session[session_id].append(dict(row))

    unscoped_run_session_ids = [session_id for session_id in session_ids if session_id not in scoped_runs]
    if unscoped_run_session_ids:
        for row in connection.execute(
            select(FactHead.__table__).where(
                FactHead.session_id.in_(unscoped_run_session_ids),
                FactHead.family.in_(run_scoped),
            )
        ).mappings():
            raw_by_session[str(row["session_id"])].append(dict(row))

    if unscoped:
        for row in connection.execute(
            select(FactHead.__table__).where(
                FactHead.session_id.in_(session_ids),
                FactHead.family.in_(unscoped),
            )
        ).mappings():
            raw_by_session[str(row["session_id"])].append(dict(row))

    for session_id, session_rows in raw_by_session.items():
        session_rows.sort(
            key=lambda head: (
                -int(head["updated_commit_seq"]),
                str(head["family"]),
                str(head["subject_key"]),
                str(head["source"]),
                str(head["source_epoch"]),
            )
        )
        if len(session_rows) > limit_per_session:
            truncated.add(session_id)
            grouped[session_id] = session_rows[:limit_per_session]
        else:
            grouped[session_id] = session_rows
    return commit_seq, grouped, truncated


def read_registry_lifecycle_heads(
    connection: Connection,
    *,
    heads_by_session: dict[str, list[dict[str, Any]]],
) -> dict[str, list[dict[str, Any]]]:
    """Read the delegation_lifecycle heads that can refine a delegation registry.

    A lifecycle edge only updates a subagent the registry already names
    (``existing_exact_link_only``), matched by item id or parent tool call under
    the registry's source and run (session_state_facts_projector
    ``_registry_items_with_lifecycle``). Every SubagentStart leaves one such
    head and nothing retires it, so a long coordinating session accumulates
    hundreds that can no longer match anything. Keeping only edges that match
    a registry member bounds what is served by the registry's item limit
    instead of by session age.
    """

    members: dict[str, dict[str, tuple[set[str], set[str]]]] = {}
    for session_id, heads in heads_by_session.items():
        for head in heads:
            if head.get("family") != "delegation":
                continue
            try:
                value = json.loads(head["value_json"])
            except (TypeError, ValueError):
                continue
            run_id = str(head.get("source_epoch") or "")
            if not isinstance(value, dict) or not run_id:
                continue
            ids, tool_ids = members.setdefault(session_id, {}).setdefault(run_id, (set(), set()))
            for item in [*(value.get("items") or []), *(value.get("recent_items") or [])]:
                if not isinstance(item, dict) or item.get("kind") not in {"subagent", "agent", "teammate", "workflow", "other"}:
                    continue
                if isinstance(item.get("id"), str) and item["id"]:
                    ids.add(item["id"])
                if isinstance(item.get("parent_tool_call_id"), str) and item["parent_tool_call_id"]:
                    tool_ids.add(item["parent_tool_call_id"])
    grouped: dict[str, list[dict[str, Any]]] = {session_id: [] for session_id in heads_by_session}
    wanted = {session_id for session_id, coordinates in members.items() if any(ids or tools for ids, tools in coordinates.values())}
    if not wanted:
        return grouped
    rows = connection.execute(
        select(FactHead.__table__)
        .where(FactHead.family == "delegation_lifecycle", FactHead.session_id.in_(sorted(wanted)))
        .order_by(FactHead.session_id.asc(), FactHead.updated_commit_seq.desc(), FactHead.subject_key.asc())
    ).mappings()
    for row in rows:
        session_id = str(row["session_id"])
        coordinate = members.get(session_id, {}).get(str(row["source_epoch"]))
        if coordinate is None:
            continue
        try:
            item = json.loads(row["value_json"]).get("item")
        except (TypeError, ValueError, AttributeError):
            continue
        if not isinstance(item, dict):
            continue
        ids, tool_ids = coordinate
        if item.get("id") in ids or (item.get("parent_tool_call_id") and item.get("parent_tool_call_id") in tool_ids):
            grouped.setdefault(session_id, []).append(dict(row))
    return grouped


def _validate_fact(fact: ReducerFact) -> ReducerFact:
    _validated_value_json(fact)
    return fact


def _validated_value_json(fact: ReducerFact) -> str:
    """Validate one fact and return its canonical value JSON, computed once."""

    if not fact.family or len(fact.family) > 32:
        raise ValueError("fact family is missing or too long")
    if not fact.subject_key or len(fact.subject_key.encode()) > 1024:
        raise ValueError("fact subject_key is missing or too long")
    if not fact.source or len(fact.source) > 64:
        raise ValueError("fact source is missing or too long")
    if fact.session_id is not None and (not fact.session_id.strip() or len(fact.session_id) > 255):
        raise ValueError("fact session_id is empty or too long")
    if len(fact.source_epoch) > 255:
        raise ValueError("fact source_epoch is too long")
    if fact.source_seq is not None and fact.source_seq < 0:
        raise ValueError("fact source_seq must be non-negative")
    if not _SHA256_RE.fullmatch(fact.dedupe_key):
        raise ValueError("fact dedupe_key must be lowercase sha256")
    if not _SHA256_RE.fullmatch(fact.evidence_hash):
        raise ValueError("fact evidence_hash must be lowercase sha256")
    value_json = fact.value_json if fact.value_json is not None else canonical_value_json(fact.value)
    encoded = value_json.encode()
    if hashlib.sha256(encoded).hexdigest() != fact.evidence_hash:
        raise ValueError("fact evidence_hash does not match canonical value")
    value_limit = MAX_DELEGATION_VALUE_JSON_BYTES if fact.family == "delegation" else MAX_VALUE_JSON_BYTES
    if len(encoded) > value_limit:
        raise ValueError("fact value exceeds reducer bound")
    if fact.raw_locator is not None and len(fact.raw_locator.encode()) > MAX_RAW_LOCATOR_BYTES:
        raise ValueError("fact raw_locator exceeds reducer bound")
    if fact.observed_at is not None:
        _aware(fact.observed_at, "observed_at")
    if fact.valid_until is not None:
        _aware(fact.valid_until, "valid_until")
    return value_json


def _candidate_predicates(fact: ReducerFact, table) -> tuple[Any, ...]:
    return (
        table.c.family == fact.family,
        table.c.subject_key == fact.subject_key,
        table.c.source == fact.source,
        table.c.source_epoch == fact.source_epoch,
    )


def _candidate_key(fact: ReducerFact) -> tuple[str, str, str, str]:
    return fact.family, fact.subject_key, fact.source, fact.source_epoch


def _candidate_scope(candidates: list[tuple[str, str, str, str]], *, name: str):
    """Materialize candidate keys so SQLite performs indexed seeks.

    SQLite plans a composite row-value ``IN (VALUES ...)`` as a full table
    scan, even when the table has an exact composite index. Joining a bounded
    candidate relation makes it the outer loop and probes that index once per
    candidate.

    The relation is ``json_each`` over one bound JSON array, so the statement
    text is the same for every batch. It was a UNION ALL of one literal SELECT
    per candidate: SQLAlchemy compiled and SQLite parsed a new ~160-branch
    statement for each of the fold's reads and prunes on every heartbeat, which
    on david010 cost ~25 ms per statement against ~2.5 ms for this form with
    the same indexed plan (console-full-control C1).
    """

    payload = json.dumps([list(candidate) for candidate in candidates], separators=(",", ":"))
    parameter = f"{name}_json"
    return (
        text(
            "SELECT json_extract(value, '$[0]') AS family, json_extract(value, '$[1]') AS subject_key, "
            "json_extract(value, '$[2]') AS source, json_extract(value, '$[3]') AS source_epoch "
            f"FROM json_each(:{parameter})"
        )
        .bindparams(**{parameter: payload})
        .columns(family=String(32), subject_key=String(1024), source=String(64), source_epoch=String(255))
        .cte(name)
    )


def _candidate_scope_join(table, scope):
    return and_(
        table.c.family == scope.c.family,
        table.c.subject_key == scope.c.subject_key,
        table.c.source == scope.c.source,
        table.c.source_epoch == scope.c.source_epoch,
    )


def _ordering_mode(fact: ReducerFact) -> str:
    return "sequenced" if fact.source_seq is not None else "observed_at"


def _position_key(fact: ReducerFact) -> str:
    if fact.source_seq is not None:
        return f"seq:{fact.source_seq:020d}"
    if fact.observed_at is None:
        raise ValueError("unsequenced fact requires observed_at")
    return f"time:{fact.observed_at.astimezone(UTC).isoformat(timespec='microseconds')}"


def _record_conflict(
    connection: Connection,
    *,
    fact: ReducerFact,
    existing_hash: str,
    position_key: str,
    conflict_kind: str,
    at: datetime,
    commit_seq,
) -> int:
    table = FactConflict.__table__
    exists = connection.execute(
        select(table.c.id).where(
            *_candidate_predicates(fact, table),
            table.c.position_key == position_key,
            table.c.incoming_hash == fact.evidence_hash,
        )
    ).scalar_one_or_none()
    if exists is not None:
        return 0
    connection.execute(
        table.insert().values(
            family=fact.family,
            subject_key=fact.subject_key,
            source=fact.source,
            source_epoch=fact.source_epoch,
            position_key=position_key,
            source_seq=fact.source_seq,
            conflict_kind=conflict_kind,
            existing_hash=existing_hash,
            incoming_hash=fact.evidence_hash,
            detected_at=at,
            commit_seq=commit_seq(),
        )
    )
    return 1


def _prune_candidate_rows(connection: Connection, table, candidate: tuple[Any, ...], keep: int) -> None:
    keep_ids = select(table.c.id).where(*candidate).order_by(table.c.id.desc()).limit(keep)
    connection.execute(delete(table).where(*candidate, table.c.id.not_in(keep_ids)))


def _prune_candidate_rows_setwise(connection: Connection, table, candidates: list[tuple[str, str, str, str]], keep: int) -> None:
    """Bound every candidate's retained rows in one statement.

    The row-wise helper issues two DELETEs per candidate, and a fact-heavy
    heartbeat touches ~186 candidates, so bounds enforcement cost more than the
    reduction it was bounding: 186ms of a 476ms batch, against 108ms for the
    actual fold.

    Same rule, expressed once: keep the `keep` highest ids per candidate. This
    must not be shared with the row-wise reducer -- the oracle compares the two,
    and a helper changed underneath both would make them agree while both moved.
    """

    if not candidates:
        return
    scope = _candidate_scope(candidates, name=f"{table.name}_prune_scope")
    ranked = (
        select(
            table.c.id,
            func.row_number()
            .over(
                partition_by=(table.c.family, table.c.subject_key, table.c.source, table.c.source_epoch),
                order_by=table.c.id.desc(),
            )
            .label("rank"),
        )
        .select_from(table.join(scope, _candidate_scope_join(table, scope)))
        .subquery()
    )
    doomed = select(ranked.c.id).where(ranked.c.rank > keep)
    connection.execute(delete(table).where(table.c.id.in_(doomed)))


def _prune_fact_family(connection: Connection, family: str, *, head_count: int | None = None) -> None:
    """Evict only the exact overflow and its child history.

    Families normally sit at their hard ceiling, so a heartbeat introducing a
    handful of new subjects should delete that same handful.  Ranking the kept
    2,048 candidates separately for heads, receipts, and conflicts made this
    small steady-state operation scan the whole family three times while
    holding catalogd's single writer.
    """

    if head_count is None:
        head_count = int(
            connection.execute(
                select(func.count()).select_from(FactHead.__table__).where(FactHead.__table__.c.family == family)
            ).scalar_one()
        )
    overflow = head_count - MAX_HEADS_PER_FAMILY
    if overflow <= 0:
        return

    heads = FactHead.__table__
    candidate_columns = (heads.c.family, heads.c.subject_key, heads.c.source, heads.c.source_epoch)
    doomed_candidates = (
        select(*candidate_columns)
        .where(heads.c.family == family)
        .order_by(
            heads.c.updated_commit_seq.asc(),
            heads.c.subject_key.desc(),
            heads.c.source.desc(),
            heads.c.source_epoch.desc(),
        )
        .limit(overflow)
    )
    for table in (FactReceipt.__table__, FactConflict.__table__):
        child_candidate = tuple_(table.c.family, table.c.subject_key, table.c.source, table.c.source_epoch)
        connection.execute(delete(table).where(table.c.family == family, child_candidate.in_(doomed_candidates)))
    connection.execute(delete(heads).where(heads.c.family == family, tuple_(*candidate_columns).in_(doomed_candidates)))


# The reducer's four prior-state reads, as fixed SQL that returns every row
# packed into one JSON value.
#
# Each row a cursor steps hands the GIL back and has to win it again. With
# catalogd's reader threads busy that costs more than the row itself: a
# 104-row read that takes 1.5 ms alone took 11-13 ms beside four reader
# threads (scripts/bench_heartbeat_apply.py). Packed, the writer crosses the
# GIL once per read and json.loads rebuilds the rows in C. The statements are
# fixed text with one JSON parameter, so they also skip SQLAlchemy's per-call
# construction and cache-key work, which on a two-fact heartbeat cost more
# than the reads.
#
# Each probe is a JSON array of [family, subject_key, source, source_epoch,
# ...extra] rows, joined on the table's own unique index exactly as
# `_candidate_scope` is.
_PROBE = (
    "SELECT json_extract(value, '$[0]') AS family, json_extract(value, '$[1]') AS subject_key, "
    "json_extract(value, '$[2]') AS source, json_extract(value, '$[3]') AS source_epoch, "
    "json_extract(value, '$[4]') AS extra_0, json_extract(value, '$[5]') AS extra_1 FROM json_each(?)"
)
_SAME_CANDIDATE = "t.family = p.family AND t.subject_key = p.subject_key AND t.source = p.source AND t.source_epoch = p.source_epoch"
_RECEIPT_COLUMNS = "t.family, t.subject_key, t.source, t.source_epoch, t.dedupe_key, t.position_key, t.evidence_hash"
_READ_RECEIPTS_BY_KEY = (
    f"WITH p AS ({_PROBE}) SELECT json_group_array(json_array(family, subject_key, source, source_epoch, "
    "dedupe_key, position_key, evidence_hash)) FROM ("
    f"SELECT {_RECEIPT_COLUMNS} FROM p JOIN fact_receipts AS t ON {_SAME_CANDIDATE} AND t.dedupe_key = p.extra_0 "
    f"UNION SELECT {_RECEIPT_COLUMNS} FROM p JOIN fact_receipts AS t ON {_SAME_CANDIDATE} AND t.position_key = p.extra_1)"
)
_READ_HEAD_POSITIONS = (
    f"WITH p AS ({_PROBE}) SELECT json_group_array(json_array(t.family, t.subject_key, t.source, t.source_epoch, "
    f"t.ordering_mode, t.source_seq, t.evidence_hash, t.observed_at)) FROM p JOIN fact_heads AS t ON {_SAME_CANDIDATE}"
)
_READ_HEAD_VALUES = (
    f"WITH p AS ({_PROBE}) SELECT json_group_array(json_array(t.family, t.subject_key, t.source, t.source_epoch, "
    f"t.ordering_mode, t.observed_at, t.value_json)) FROM p JOIN fact_heads AS t ON {_SAME_CANDIDATE}"
)
_READ_CONFLICT_MARKERS = (
    f"WITH p AS ({_PROBE}) SELECT json_group_array(json_array(t.family, t.subject_key, t.source, t.source_epoch, "
    "t.position_key, t.incoming_hash)) FROM p JOIN fact_conflicts AS t "
    f"ON {_SAME_CANDIDATE} AND t.position_key = p.extra_0 AND t.incoming_hash = p.extra_1"
)


def _read_packed(connection: Connection, sql: str, probes: list[tuple[Any, ...]]) -> list[list[Any]]:
    payload = json.dumps([list(probe) for probe in probes], separators=(",", ":"))
    return json.loads(connection.exec_driver_sql(sql, (payload,)).scalar_one())


def _head_datetime_processor(connection: Connection):
    """How SQLAlchemy turns a stored fact_heads timestamp into the value it returns."""

    column_type = FactHead.__table__.c.observed_at.type
    return column_type.dialect_impl(connection.dialect).result_processor(connection.dialect, None)


def _read_head_positions(connection: Connection, candidates: list[tuple[str, str, str, str]]) -> list[tuple[Any, ...]]:
    """(family, subject_key, source, source_epoch, ordering_mode, source_seq, evidence_hash, observed_at)."""

    if not candidates:
        return []
    to_datetime = _head_datetime_processor(connection)
    return [
        (*row[:7], None if row[7] is None or to_datetime is None else to_datetime(row[7]))
        for row in _read_packed(connection, _READ_HEAD_POSITIONS, candidates)
    ]


def _read_head_values(connection: Connection, candidates: list[tuple[str, str, str, str]]) -> list[tuple[Any, ...]]:
    """(family, subject_key, source, source_epoch, ordering_mode, observed_at, value_json)."""

    if not candidates:
        return []
    to_datetime = _head_datetime_processor(connection)
    return [
        (*row[:5], None if row[5] is None or to_datetime is None else to_datetime(row[5]), row[6])
        for row in _read_packed(connection, _READ_HEAD_VALUES, candidates)
    ]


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


def _aware(value: datetime, field: str) -> datetime:
    if value.tzinfo is None:
        raise ValueError(f"{field} must include a timezone")
    return value.astimezone(UTC)


def _sqlite_datetime(value: object) -> datetime | None:
    if value is None:
        return None
    if not isinstance(value, datetime):
        raise RuntimeError("catalog fact timestamp is invalid")
    return value.replace(tzinfo=UTC) if value.tzinfo is None else value.astimezone(UTC)


def _parse_wire_datetime(value: object, field: str, *, nullable: bool = False) -> datetime | None:
    if value is None and nullable:
        return None
    if not isinstance(value, str):
        raise ValueError(f"machine evidence {field} must be an RFC3339 string")
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00")).astimezone(UTC)
    except ValueError as exc:
        raise ValueError(f"machine evidence {field} must be an RFC3339 string") from exc


__all__ = [
    "MAX_HEADS_PER_FAMILY",
    "MAX_REDUCER_FACTS",
    "ReducerFact",
    "ReducerResult",
    "canonical_evidence_hash",
    "canonical_value_json",
    "read_fact_heads",
    "read_bounded_session_fact_heads",
    "read_session_fact_heads",
    "reducer_facts_from_machine_evidence",
    "reduce_fact_batch",
]


# Families whose facts are standing statements the machine re-observes on a
# timer rather than events. Only the observation time and validity move between
# re-observations, and readers treat the head as present until it ages out.
RENEWAL_FAMILIES = frozenset({"continuation"})
_RENEWAL_TIME_KEYS = ("observed_at", "valid_until")


def _without_renewal_times(value: dict[str, Any]) -> dict[str, Any]:
    return {key: item for key, item in value.items() if key not in _RENEWAL_TIME_KEYS}


def coalesce_renewals(connection: Connection, facts: list[ReducerFact]) -> tuple[list[ReducerFact], int]:
    """Drop re-observations that only move a still-fresh head's timestamps.

    The engine re-sends every retained launch contract about once a minute
    with a new ``observed_at`` and a ``valid_until`` 20 minutes out. Each one
    hashed differently, so on david010 the reducer rewrote ~1,000 continuation
    heads and receipts a minute (17 writes/s) to say nothing new, and those
    facts filled the 256-fact window of nearly every heartbeat.

    A renewal is written once the head has used half of the incoming fact's
    validity window, so the head is refreshed well before it expires and never
    reads older than that half-window (10 minutes for contracts, against the
    12-hour retention readers apply). Any change in content is written at once.
    """

    renewals = [
        fact
        for fact in facts
        if fact.family in RENEWAL_FAMILIES
        and fact.source_seq is None
        and fact.observed_at is not None
        and fact.valid_until is not None
        and fact.valid_until > fact.observed_at
    ]
    if not renewals:
        return facts, 0
    current: dict[tuple[str, str, str, str], tuple[datetime | None, str]] = {}
    for row in _read_head_values(connection, sorted({_candidate_key(fact) for fact in renewals})):
        if row[4] == "observed_at":
            current[(row[0], row[1], row[2], row[3])] = (_sqlite_datetime(row[5]), row[6])

    dropped: set[int] = set()
    for fact in renewals:
        head = current.get(_candidate_key(fact))
        if head is None or head[0] is None:
            continue
        head_observed, head_value_json = head
        assert fact.observed_at is not None and fact.valid_until is not None
        half_window = (fact.valid_until - fact.observed_at) / 2
        if not (head_observed <= fact.observed_at < head_observed + half_window):
            continue
        try:
            head_value = json.loads(head_value_json)
        except ValueError:
            continue
        if isinstance(head_value, dict) and _without_renewal_times(head_value) == _without_renewal_times(fact.value):
            dropped.add(id(fact))
    if not dropped:
        return facts, 0
    return [fact for fact in facts if id(fact) not in dropped], len(dropped)


def reduce_fact_batch_setwise(
    connection: Connection,
    facts: list[ReducerFact],
    *,
    received_at: datetime,
    commit_seq_override: int | None = None,
) -> ReducerResult:
    """Reduce one batch with a statement count independent of batch size.

    The row-wise reducer issues at least three queries per fact, so a 256-fact
    heartbeat cost 768+ sequential round trips while holding the single writer.

    The rewrite is not a translation of the loop into SQL. Facts interact only
    within a candidate (family, subject_key, source, source_epoch), and every
    per-candidate input is already bounded -- one head, at most
    MAX_RECEIPTS_PER_CANDIDATE receipts, at most MAX_CONFLICTS_PER_CANDIDATE
    conflicts. So the whole decision state for a batch can be loaded in three
    queries, folded in memory with exactly the original sequential logic, and
    written back in three bulk statements.

    Keeping the fold in Python is deliberate. The head outcome depends on
    earlier facts in the same batch, and expressing that cascade as set
    operations is where an "equivalent" rewrite silently stops being
    equivalent. Reproducing it in memory makes the semantics preserved by
    construction, and the differential oracle proves it.
    """

    started_at = time.perf_counter()
    if len(facts) > MAX_REDUCER_FACTS:
        raise ValueError(f"reducer batch exceeds {MAX_REDUCER_FACTS} facts")
    received_at = _aware(received_at, "received_at")
    prepared, batch_duplicates, batch_conflicts = _prepare_batch(facts)
    prepared_at = time.perf_counter()
    current_commit = _current_commit_seq(connection)
    if commit_seq_override is not None and commit_seq_override != current_commit:
        raise ValueError("reducer commit_seq_override must equal the current catalog commit")

    allocated_commit: int | None = None
    changed_heads = stale = conflicts = 0
    changed_session_ids: set[str] = set()
    duplicates = batch_duplicates
    touched_candidates: dict[tuple[str, str, str, str], ReducerFact] = {}

    def commit_seq() -> int:
        nonlocal allocated_commit
        if allocated_commit is None:
            allocated_commit = commit_seq_override if commit_seq_override is not None else _advance_commit_seq(connection, received_at)
        return allocated_commit

    receipts = FactReceipt.__table__
    heads = FactHead.__table__
    conflict_table = FactConflict.__table__

    candidates = {_candidate_key(fact) for fact, _ in prepared}
    candidates.update(_candidate_key(incoming) for _winner, incoming in batch_conflicts)
    if not candidates:
        return ReducerResult(
            commit_seq=current_commit,
            changed_heads=0,
            duplicates=duplicates,
            stale=0,
            conflicts=0,
        )

    candidate_list = sorted(candidates)

    # Three reads for the whole batch, replacing three reads per fact. Each
    # reads only the rows the fold can consult: a fact looks up its own
    # dedupe key, its own position and its own conflict marker, never the rest
    # of its candidate's history. Reading every retained receipt (up to 16 per
    # candidate) made a heartbeat that changed nothing fetch ~1,000 rows. No
    # lookup below can miss a row the full read would have found, so the fold
    # decides exactly as before; the bounds that used to count the full read
    # are enforced after it without counting (see the prunes below).
    dedupe_index: dict[tuple[str, str, str, str], dict[str, str]] = {}
    position_index: dict[tuple[str, str, str, str], dict[str, str]] = {}
    receipt_probes = sorted({(*_candidate_key(fact), fact.dedupe_key, _position_key(fact)) for fact, _ in prepared})
    for row in _read_packed(connection, _READ_RECEIPTS_BY_KEY, receipt_probes) if receipt_probes else ():
        key = (row[0], row[1], row[2], row[3])
        dedupe_index.setdefault(key, {})[str(row[4])] = str(row[6])
        position_index.setdefault(key, {})[str(row[5])] = str(row[6])

    head_index: dict[tuple[str, str, str, str], dict[str, Any]] = {}
    for row in _read_head_positions(connection, candidate_list):
        key = (row[0], row[1], row[2], row[3])
        head_index[key] = {
            "ordering_mode": str(row[4]),
            "source_seq": row[5],
            "evidence_hash": str(row[6]),
            "observed_at": _sqlite_datetime(row[7]),
        }

    known_conflicts: set[tuple[tuple[str, str, str, str], str, str]] = set()
    conflict_probes = sorted(
        {(*_candidate_key(fact), _position_key(fact), fact.evidence_hash) for fact, _ in prepared}
        | {(*_candidate_key(incoming), _position_key(incoming), incoming.evidence_hash) for _winner, incoming in batch_conflicts}
    )
    for row in _read_packed(connection, _READ_CONFLICT_MARKERS, conflict_probes):
        known_conflicts.add(((row[0], row[1], row[2], row[3]), str(row[4]), str(row[5])))

    read_at = time.perf_counter()
    pending_heads: dict[tuple[str, str, str, str], dict[str, Any]] = {}
    pending_receipts: list[dict[str, Any]] = []
    pending_conflicts: list[dict[str, Any]] = []

    def note_conflict(fact: ReducerFact, *, existing_hash: str, position_key: str, kind: str) -> int:
        """In-memory twin of `_record_conflict`, including its replay suppression."""

        candidate = _candidate_key(fact)
        marker = (candidate, position_key, fact.evidence_hash)
        if marker in known_conflicts:
            return 0
        known_conflicts.add(marker)
        pending_conflicts.append(
            {
                "family": fact.family,
                "subject_key": fact.subject_key,
                "source": fact.source,
                "source_epoch": fact.source_epoch,
                "position_key": position_key,
                "source_seq": fact.source_seq,
                "conflict_kind": kind,
                "existing_hash": existing_hash,
                "incoming_hash": fact.evidence_hash,
                "detected_at": received_at,
                "commit_seq": commit_seq(),
            }
        )
        return 1

    for fact, value_json in prepared:
        candidate = _candidate_key(fact)
        position_key = _position_key(fact)
        ordering_mode = _ordering_mode(fact)

        dedupe_hit = dedupe_index.get(candidate, {}).get(fact.dedupe_key)
        if dedupe_hit is not None:
            if dedupe_hit == fact.evidence_hash:
                duplicates += 1
            else:
                conflicts += note_conflict(fact, existing_hash=dedupe_hit, position_key=position_key, kind="dedupe_key_reuse")
                touched_candidates[candidate] = fact
            continue

        position_hit = position_index.get(candidate, {}).get(position_key)
        if position_hit is not None:
            if position_hit == fact.evidence_hash:
                duplicates += 1
            else:
                conflicts += note_conflict(fact, existing_hash=position_hit, position_key=position_key, kind="source_position_reuse")
                touched_candidates[candidate] = fact
            continue

        head = head_index.get(candidate)
        if head is not None:
            if head["ordering_mode"] != ordering_mode:
                conflicts += note_conflict(
                    fact,
                    existing_hash=head["evidence_hash"],
                    position_key=position_key,
                    kind="ordering_mode_change",
                )
                touched_candidates[candidate] = fact
                continue
            if ordering_mode == "sequenced":
                head_seq = int(head["source_seq"])
                assert fact.source_seq is not None
                if int(fact.source_seq) < head_seq:
                    stale += 1
                    continue
                if int(fact.source_seq) == head_seq:
                    if head["evidence_hash"] == fact.evidence_hash:
                        duplicates += 1
                    else:
                        conflicts += note_conflict(
                            fact,
                            existing_hash=head["evidence_hash"],
                            position_key=position_key,
                            kind="head_position_reuse",
                        )
                        touched_candidates[candidate] = fact
                    continue
            else:
                head_observed = head["observed_at"]
                assert fact.observed_at is not None
                if head_observed is not None and fact.observed_at < head_observed:
                    stale += 1
                    continue
                if head_observed is not None and fact.observed_at == head_observed:
                    if head["evidence_hash"] == fact.evidence_hash:
                        duplicates += 1
                    else:
                        conflicts += note_conflict(
                            fact,
                            existing_hash=head["evidence_hash"],
                            position_key=position_key,
                            kind="head_position_reuse",
                        )
                        touched_candidates[candidate] = fact
                    continue

        seq = commit_seq()
        pending_heads[candidate] = {
            "family": fact.family,
            "subject_key": fact.subject_key,
            "source": fact.source,
            "source_epoch": fact.source_epoch,
            "session_id": fact.session_id,
            "ordering_mode": ordering_mode,
            "source_seq": fact.source_seq,
            "evidence_hash": fact.evidence_hash,
            "observed_at": fact.observed_at,
            "valid_until": fact.valid_until,
            "value_json": value_json,
            "raw_locator": fact.raw_locator,
            "updated_commit_seq": seq,
            "received_at": received_at,
        }
        pending_receipts.append(
            {
                "family": fact.family,
                "subject_key": fact.subject_key,
                "source": fact.source,
                "source_epoch": fact.source_epoch,
                "position_key": position_key,
                "source_seq": fact.source_seq,
                "dedupe_key": fact.dedupe_key,
                "evidence_hash": fact.evidence_hash,
                "received_at": received_at,
                "commit_seq": seq,
            }
        )
        # Later facts in this batch must see what this one just established,
        # exactly as they would have seen the row-wise writes.
        dedupe_index.setdefault(candidate, {})[fact.dedupe_key] = fact.evidence_hash
        # The position update cannot be observed today: `_prepare_batch` emits
        # exactly one winner per (candidate, position_key), so no later fact in
        # this batch can read it. Mutation testing confirms removing it changes
        # nothing. It is kept because it mirrors the row-wise write and would
        # become load-bearing the moment that grouping changes.
        position_index.setdefault(candidate, {})[position_key] = fact.evidence_hash
        head_index[candidate] = {
            "ordering_mode": ordering_mode,
            "source_seq": fact.source_seq,
            "evidence_hash": fact.evidence_hash,
            "observed_at": fact.observed_at,
        }
        touched_candidates[candidate] = fact
        changed_heads += 1
        if fact.session_id:
            changed_session_ids.add(str(fact.session_id))

    for winner, incoming in batch_conflicts:
        conflicts += note_conflict(
            incoming,
            existing_hash=winner.evidence_hash,
            position_key=_position_key(incoming),
            kind="same_batch_position_reuse",
        )
        touched_candidates[_candidate_key(incoming)] = incoming

    decided_at = time.perf_counter()
    # Three writes for the whole batch. Receipt insertion order is preserved
    # because retention keeps the highest ids, so a reordered insert would
    # silently change which receipts survive pruning.
    if pending_heads:
        head_rows = list(pending_heads.values())
        # executemany of one cached statement, not a multi-row VALUES: that
        # form is compiled afresh for every batch, and compiling a 69-row
        # upsert cost ~17 ms of a ~20 ms write. Candidates are unique per
        # batch, so no two rows touch the same head and order cannot matter.
        statement = sqlite_insert(heads)
        statement = statement.on_conflict_do_update(
            index_elements=[heads.c.family, heads.c.subject_key, heads.c.source, heads.c.source_epoch],
            set_={
                column: getattr(statement.excluded, column)
                for column in (
                    "session_id",
                    "ordering_mode",
                    "source_seq",
                    "evidence_hash",
                    "observed_at",
                    "valid_until",
                    "value_json",
                    "raw_locator",
                    "updated_commit_seq",
                    "received_at",
                )
            },
        )
        connection.execute(statement, head_rows)
    heads_written_at = time.perf_counter()
    if pending_receipts:
        connection.execute(receipts.insert(), pending_receipts)
    receipts_written_at = time.perf_counter()
    if pending_conflicts:
        connection.execute(conflict_table.insert(), pending_conflicts)

    fold_finished_at = time.perf_counter()
    # Every touched candidate is bounded, rather than only those whose full
    # history the fold used to count. The bound keeps the newest rows, so on a
    # candidate already within it the DELETE matches nothing: the rows that
    # survive are the same, without reading a candidate's history to decide.
    pruned_candidates = sorted(touched_candidates)
    _prune_candidate_rows_setwise(connection, FactReceipt.__table__, pruned_candidates, MAX_RECEIPTS_PER_CANDIDATE)
    _prune_candidate_rows_setwise(connection, FactConflict.__table__, pruned_candidates, MAX_CONFLICTS_PER_CANDIDATE)
    candidate_pruned_at = time.perf_counter()
    for family in sorted({fact.family for fact in touched_candidates.values()}):
        # The family sweep is O(family size), not O(batch): it ranks every head
        # in the family to find the 2048 it keeps, and it ran on every heartbeat
        # regardless of whether the family was anywhere near that bound. One
        # indexed COUNT decides whether the sweep can delete anything at all.
        #
        # Equivalent because the sweep's own predicate is `candidate NOT IN (top
        # 2048)`: when the family holds no more than 2048 heads that set is
        # empty, so every DELETE in the sweep matches nothing. Child rows cannot
        # outlive that -- receipts and conflicts are only written for a candidate
        # that has a head, and eviction removes a candidate's children in the
        # same statement -- so skipping cannot strand them either.
        head_count = connection.execute(
            select(func.count()).select_from(FactHead.__table__).where(FactHead.__table__.c.family == family)
        ).scalar_one()
        if head_count > MAX_HEADS_PER_FAMILY:
            _prune_fact_family(connection, family, head_count=int(head_count))

    # The fold is three reads and three writes; everything after it is bounds
    # enforcement, which is per candidate and per family rather than per fact.
    # Splitting them says which half is left to fix, instead of attributing the
    # whole stage to "the reducer" the way the first measurement did.
    total_ms = (time.perf_counter() - started_at) * 1000.0
    if total_ms >= _REDUCER_SLOW_MS:
        logging.getLogger(__name__).warning(
            "reduce_fact_batch_setwise took %.0fms: fold=%.0fms (prepare=%.0fms read=%.0fms decide=%.0fms "
            "write_heads=%.0fms write_receipts=%.0fms write_conflicts=%.0fms) prune_candidates=%.0fms "
            "prune_families=%.0fms (facts=%d candidates=%d families=%d heads=%d receipts=%d)",
            total_ms,
            (fold_finished_at - started_at) * 1000.0,
            (prepared_at - started_at) * 1000.0,
            (read_at - prepared_at) * 1000.0,
            (decided_at - read_at) * 1000.0,
            (heads_written_at - decided_at) * 1000.0,
            (receipts_written_at - heads_written_at) * 1000.0,
            (fold_finished_at - receipts_written_at) * 1000.0,
            (candidate_pruned_at - fold_finished_at) * 1000.0,
            (time.perf_counter() - candidate_pruned_at) * 1000.0,
            len(prepared),
            len(touched_candidates),
            len({fact.family for fact in touched_candidates.values()}),
            len(pending_heads),
            len(pending_receipts),
        )

    return ReducerResult(
        commit_seq=allocated_commit if allocated_commit is not None else current_commit,
        changed_heads=changed_heads,
        duplicates=duplicates,
        stale=stale,
        conflicts=conflicts,
        changed_session_ids=frozenset(changed_session_ids),
    )
