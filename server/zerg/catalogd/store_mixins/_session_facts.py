"""Session fact snapshot assembly, continuation lineage, and live-control DTO helpers."""

from __future__ import annotations

import functools
import hashlib
import json
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from typing import Any

from sqlalchemy import Connection
from sqlalchemy import DateTime
from sqlalchemy import String
from sqlalchemy import bindparam
from sqlalchemy import column
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select

from zerg.catalogd.models import LegacyMigrationSession
from zerg.catalogd.models import RawObject as LiveRawObject
from zerg.catalogd.models import RenderGeneration
from zerg.catalogd.models import RenderObject
from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.store_mixins._common import _CONTROL_LEASE_TTL
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_HEARTBEAT_FIELDS
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_RAW_FIELDS
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_RAW_MAX_BYTES
from zerg.catalogd.store_mixins._common import SESSION_CONNECTION_LIMIT
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _bounded_pause_projection
from zerg.catalogd.store_mixins._common import _decode_json_object
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.catalogd.store_mixins._common import _jsonable_catalog_value
from zerg.catalogd.store_mixins._common import _row_dto
from zerg.catalogd.store_mixins._common import _truncate_utf8
from zerg.catalogd.store_mixins._common import runtime_failure_facts
from zerg.catalogd.store_mixins._console_turns import _interaction_dto
from zerg.catalogd.store_mixins._provider_facts import _COMPACT_DELEGATION_PROVIDER_FACT_LIMITS
from zerg.catalogd.store_mixins._provider_facts import _latest_provider_facts_by_session
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionLivePreview
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.provider_contract.session_title import sanitize_timeline_title
from zerg.services.helm_ownership import latest_run_order_by


def _storage_catalog_compat_row(row) -> dict[str, Any]:
    ai_title = str(row["anchor_title"] or "").strip()
    return {
        "session_id": str(row["session_id"]),
        "provider": str(row["provider"]),
        "environment": str(row["environment"]),
        "project": row["project"],
        "device_id": str(row["machine_id"]),
        "device_name": str(row["machine_id"]),
        "cwd": row["cwd"],
        "git_repo": row["git_repo"],
        "git_branch": row["git_branch"],
        "started_at": row["started_at"],
        "ended_at": row["ended_at"],
        # Storage ``ended_at`` is the transcript/source high-water timestamp.
        # Session closure is explicit, monotonic catalog state and must never
        # be inferred from a quiet or fully shipped transcript.
        "closed_at": None,
        "close_reason": None,
        "last_activity_at": row["last_activity_at"],
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "summary": None,
        "summary_title": row["summary_title"],
        "anchor_title": ai_title or None,
        "anchor_title_source": (row["anchor_title_source"] if ai_title else None),
        "title_retry_at": row["title_retry_at"],
        "title_last_error": row["title_last_error"],
        "first_user_message_preview": row["first_user_message_preview"],
        "transcript_revision": int(row["transcript_revision"]),
        "summary_revision": 0,
        "last_console_result_at": None,
        "last_console_result_outcome": None,
        "last_read_at": None,
        "done_at": None,
        "last_user_input_at": row["last_user_input_at"],
        "turn_state": row.get("turn_state"),
        "primary_thread_id": None,
        "notification_muted": bool(row["notification_muted"]),
        "origin_kind": row["origin_kind"],
        "hidden_from_default_timeline": int(row["hidden_from_default_timeline"]),
        "user_hidden_from_timeline": int(row["user_hidden_from_timeline"] or 0),
        "user_hidden_at": row["user_hidden_at"],
        "launch_actor": row["launch_actor"],
        "launch_surface": row["launch_surface"],
        "permission_mode": "bypass",
        # Storage rows carry no posture of their own, so this is a placeholder
        # rather than an observation. Leaving the source unset is what keeps a
        # caller from reading it as one.
        "permission_mode_source": None,
    }


def _machine_is_automation(connection: Connection, *, owner_id: object, machine_id: str) -> bool:
    """Whether the owner marked this machine's credentials automation.

    Read inside the commit's own transaction, not from the request's auth
    snapshot, so an envelope authenticated just before the machine was marked
    cannot slip past both the backfill and ingest
    (docs/specs/automation-machine-credentials.md).
    """

    if owner_id is None:
        return False
    try:
        owner = int(str(owner_id))
    except ValueError:
        return False
    token = LiveDeviceToken.__table__
    return (
        connection.execute(
            select(token.c.id)
            .where(
                token.c.owner_id == owner,
                token.c.device_id == machine_id,
                token.c.revoked_at.is_(None),
                token.c.automation.is_(True),
            )
            .limit(1)
        ).first()
        is not None
    )


_STORAGE_CATALOG_OVERLAY_FIELDS = frozenset(
    {
        "ended_at",
        "last_activity_at",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "summary_title",
        "anchor_title",
        "anchor_title_source",
        "title_retry_at",
        "title_last_error",
        "first_user_message_preview",
        "transcript_revision",
        "turn_state",
    }
)

_STORAGE_CATALOG_FALLBACK_FIELDS = frozenset(
    {
        "project",
        "cwd",
        "git_repo",
        "git_branch",
        "device_name",
        "origin_kind",
        "launch_actor",
        "launch_surface",
    }
)


def _merge_storage_catalog_row(storage_row, live_catalog_row) -> dict[str, Any]:
    """Combine archive facts with live session identity and disposition.

    Storage owns transcript/archive progress. The live catalog owns explicit
    closure, control identity, launch provenance, and user preferences. A
    storage-only historical session remains open at the session level even if
    its transcript has an ``ended_at`` high-water mark.
    """

    storage_catalog = _storage_catalog_compat_row(storage_row)
    if live_catalog_row is None:
        return storage_catalog

    merged = dict(live_catalog_row)
    for field in _STORAGE_CATALOG_OVERLAY_FIELDS:
        merged[field] = storage_catalog[field]
    for field in _STORAGE_CATALOG_FALLBACK_FIELDS:
        if merged.get(field) is None:
            merged[field] = storage_catalog[field]
    return merged


def _legacy_migration_run_dto(row) -> dict[str, Any]:
    return {
        "run_id": str(row["run_id"]),
        "legacy_high_watermark": str(row["legacy_high_watermark"]),
        "expected_session_count": int(row["expected_session_count"]),
        "state": str(row["state"]),
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
        "completed_at": _encode_datetime(row["completed_at"]),
    }


def _legacy_migration_summary(connection, run_id: str) -> dict[str, Any]:
    rows = LegacyMigrationSession.__table__
    state_counts = {
        str(state): int(count)
        for state, count in connection.execute(
            select(rows.c.state, func.count()).where(rows.c.run_id == run_id).group_by(rows.c.state)
        ).all()
    }
    totals = connection.execute(
        select(
            func.count(),
            func.coalesce(func.sum(rows.c.source_expected), 0),
            func.coalesce(func.sum(rows.c.source_covered), 0),
            func.coalesce(func.sum(rows.c.source_missing), 0),
            func.coalesce(func.sum(rows.c.media_expected), 0),
            func.coalesce(func.sum(rows.c.media_covered), 0),
            func.coalesce(func.sum(rows.c.media_missing), 0),
        ).where(rows.c.run_id == run_id)
    ).one()
    return {
        "registered_session_count": int(totals[0]),
        "state_counts": {state: state_counts.get(state, 0) for state in ("pending", "migrating", "verified", "degraded")},
        "source_expected": int(totals[1]),
        "source_covered": int(totals[2]),
        "source_missing": int(totals[3]),
        "media_expected": int(totals[4]),
        "media_covered": int(totals[5]),
        "media_missing": int(totals[6]),
    }


def _storage_card_compat_row(row) -> dict[str, Any]:
    title = sanitize_timeline_title(row["anchor_title"], max_words=6) or sanitize_timeline_title(
        row["first_user_message_preview"], max_words=6
    )
    return {
        "session_id": str(row["session_id"]),
        "last_activity_at": row["last_activity_at"],
        "summary_title": title,
        "first_user_message_preview": row["first_user_message_preview"],
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "transcript_revision": int(row["transcript_revision"]),
        "archive_state": "current" if row["render_state"] == "ready" else "pending",
    }


def _raw_transcript_heads(connection: Connection, session_ids: Sequence[str]) -> dict[str, Mapping[str, Any]]:
    """Each session's newest rendered raw commit and newest append, by session id.

    Equal to ``max(commit_seq)`` over live raw objects that carry a live render
    and ``max(sealed_at)`` over live raw objects, grouped by session. Grouping
    visited every raw object of the session and probed render_objects for each:
    83 ms for a 15k-object session on david010, paid by every timeline card and
    session read that included it. Each value is now one backward walk of
    ``ix_raw_objects_session_commit`` / ``ix_raw_objects_session_sealed`` that
    stops at its first match. Sessions with no live raw object are absent, as
    they were from the grouped read.
    """

    requested = list(dict.fromkeys(str(value) for value in session_ids))
    if not requested:
        return {}
    rows = connection.execute(_raw_transcript_heads_statement(), {"raw_transcript_ids_json": json.dumps(requested)}).mappings()
    return {str(row["session_id"]): row for row in rows if row["last_append_at"] is not None}


@functools.cache
def _raw_transcript_heads_statement() -> Any:
    """``_raw_transcript_heads``'s statement, built once; the ids are one bound JSON array."""

    # json_each drives one row per requested id; SQLite cannot name a VALUES
    # list's columns, and IN (...) has no row to correlate against.
    ids = (
        func.json_each(bindparam("raw_transcript_ids_json", type_=String()))
        .table_valued(column("value", String))
        .alias("raw_transcript_ids")
    )
    raw = LiveRawObject.__table__
    source_revision = (
        select(raw.c.commit_seq)
        .where(
            raw.c.session_id == ids.c.value,
            raw.c.retired_at.is_(None),
            select(RenderObject.object_id)
            .where(
                RenderObject.source_envelope_id == raw.c.envelope_id,
                RenderObject.retired_at.is_(None),
            )
            .exists(),
        )
        .order_by(raw.c.commit_seq.desc())
        .limit(1)
        .scalar_subquery()
    )
    last_append_at = (
        select(raw.c.sealed_at)
        .where(raw.c.session_id == ids.c.value, raw.c.retired_at.is_(None))
        .order_by(raw.c.sealed_at.desc())
        .limit(1)
        .scalar_subquery()
    )
    statement = select(
        ids.c.value.label("session_id"),
        source_revision.label("source_revision"),
        last_append_at.label("last_append_at"),
    ).select_from(ids)
    statement._generate_cache_key()
    return statement


@functools.cache
def _session_fact_statements() -> SimpleNamespace:
    """Every statement ``_assemble_session_facts`` runs, built once with its values bound.

    Building these selects and generating their cache keys was most of the
    assembly's cost: ~4 ms of Python per session on the dogfood catalog,
    against 0.35 ms in SQLite. Lists bind as expanding parameters, exactly as
    ``in_([...])`` binds them when built per call.
    """

    catalog_table = LiveSessionCatalog.__table__
    card_table = LiveTimelineCard.__table__
    runtime_table = LiveRuntimeState.__table__
    interaction_table = LiveInteractionRequest.__table__
    heartbeat_table = LiveHeartbeatStamp.__table__
    readiness_table = LiveLaunchReadiness.__table__
    thread_table = LiveSessionThread.__table__
    run_table = LiveSessionRun.__table__
    connection_table = LiveSessionConnection.__table__
    control_lease_table = LiveControlLease.__table__
    live_preview_table = LiveSessionLivePreview.__table__
    alias_table = LiveSessionThreadAlias.__table__
    console_turn_table = LiveConsoleTurn.__table__
    storage_table = StorageSession.__table__
    live_session_table = LiveSession.__table__
    tombstone_table = LiveSessionTombstone.__table__
    outbox_table = LiveArchiveOutbox.__table__
    receipt_table = LiveSessionInputReceipt.__table__
    session_ids = bindparam("session_ids", expanding=True)
    thread_ids = bindparam("thread_ids", expanding=True)
    observed_at = bindparam("observed_at", type_=DateTime(timezone=True))
    turn_priority = ("queued", "starting", "active", "draining")

    ranked_console_prompts = (
        select(
            console_turn_table.c.session_id,
            func.substr(receipt_table.c.text, 1, 500).label("console_prompt_preview"),
            func.row_number()
            .over(
                partition_by=console_turn_table.c.session_id,
                order_by=(console_turn_table.c.created_at.asc(), console_turn_table.c.id.asc()),
            )
            .label("prompt_rank"),
        )
        .select_from(console_turn_table.join(receipt_table, receipt_table.c.id == console_turn_table.c.receipt_id))
        .where(
            console_turn_table.c.session_id.in_(bindparam("console_session_ids", expanding=True)),
            func.coalesce(console_turn_table.c.origin, "user") == "user",
            func.length(func.trim(receipt_table.c.text)) > 0,
        )
        .subquery()
    )
    ranked_control_leases = (
        select(
            control_lease_table,
            func.row_number()
            .over(
                partition_by=control_lease_table.c.session_id,
                order_by=(control_lease_table.c.heartbeat_at.desc(), control_lease_table.c.id.desc()),
            )
            .label("lease_rank"),
        )
        .where(control_lease_table.c.session_id.in_(session_ids))
        .subquery()
    )
    statements = SimpleNamespace(
        tombstoned=select(tombstone_table.c.session_id).where(tombstone_table.c.session_id.in_(session_ids)),
        catalogs=select(catalog_table).where(catalog_table.c.session_id.in_(session_ids)),
        cards=select(card_table).where(card_table.c.session_id.in_(session_ids)),
        storage=select(storage_table).where(
            storage_table.c.session_id.in_(session_ids),
            ~select(tombstone_table.c.session_id).where(tombstone_table.c.session_id == storage_table.c.session_id).exists(),
        ),
        owners=select(live_session_table.c.session_id, live_session_table.c.owner_id).where(
            live_session_table.c.session_id.in_(session_ids)
        ),
        launch_owners=select(
            LiveSessionLaunchAttempt.__table__.c.session_id,
            LiveSessionLaunchAttempt.__table__.c.owner_id,
        ).where(
            LiveSessionLaunchAttempt.__table__.c.session_id.in_(bindparam("launch_owner_session_ids", expanding=True)),
            LiveSessionLaunchAttempt.__table__.c.owner_id.is_not(None),
        ),
        console_owners=select(
            outbox_table.c.idempotency_key,
            func.json_extract(outbox_table.c.payload_json, "$.session.owner_id").label("owner_id"),
        ).where(outbox_table.c.idempotency_key.in_(bindparam("outbox_keys", expanding=True))),
        render_revisions=select(RenderGeneration.generation_id, RenderGeneration.commit_seq).where(
            RenderGeneration.generation_id.in_(bindparam("render_generation_ids", expanding=True))
        ),
        runtime=select(runtime_table)
        .where(runtime_table.c.session_id.in_(session_ids))
        .order_by(
            runtime_table.c.updated_at.desc(),
            runtime_table.c.runtime_version.desc(),
            runtime_table.c.runtime_key.desc(),
        ),
        readiness=select(readiness_table).where(readiness_table.c.session_id.in_(session_ids)),
        pending_interactions=select(interaction_table)
        .where(
            interaction_table.c.session_id.in_(session_ids),
            interaction_table.c.status == "pending",
            or_(interaction_table.c.expires_at.is_(None), interaction_table.c.expires_at > observed_at),
        )
        .order_by(
            interaction_table.c.last_seen_at.desc(),
            interaction_table.c.occurred_at.desc(),
            interaction_table.c.id.desc(),
        ),
        latest_heartbeat=select(heartbeat_table)
        .where(heartbeat_table.c.device_id == bindparam("device_id"))
        .order_by(heartbeat_table.c.received_at.desc(), heartbeat_table.c.id.desc())
        .limit(1),
        threads=select(thread_table)
        .where(thread_table.c.session_id.in_(session_ids))
        .order_by(thread_table.c.created_at.asc(), thread_table.c.id.asc()),
        # Newest started_at always wins so an ancient orphaned open run cannot
        # outrank a newer ended run; within the same started_at tick, an open
        # run (ended_at IS NULL) outranks already-ended runs so fast retries are
        # not hidden by random UUID4 lexicographic order.
        runs=select(run_table).where(run_table.c.thread_id.in_(thread_ids)).order_by(*latest_run_order_by(run_table.c)),
        connections=select(connection_table)
        .where(connection_table.c.run_id.in_(bindparam("run_ids", expanding=True)))
        .order_by(connection_table.c.acquired_at.asc(), connection_table.c.id.asc()),
        console_turns=select(console_turn_table)
        .where(
            console_turn_table.c.session_id.in_(session_ids),
            console_turn_table.c.state.in_(turn_priority),
        )
        .order_by(console_turn_table.c.created_at.asc(), console_turn_table.c.id.asc()),
        console_prompts=select(ranked_console_prompts.c.session_id, ranked_console_prompts.c.console_prompt_preview).where(
            ranked_console_prompts.c.prompt_rank == 1
        ),
        control_leases=select(ranked_control_leases)
        .where(ranked_control_leases.c.lease_rank <= 8)
        .order_by(
            ranked_control_leases.c.session_id.asc(),
            ranked_control_leases.c.heartbeat_at.desc(),
            ranked_control_leases.c.id.desc(),
        ),
        live_previews=select(live_preview_table).where(
            live_preview_table.c.session_id.in_(session_ids),
            live_preview_table.c.superseded_at.is_(None),
        ),
        aliases=select(alias_table)
        .where(alias_table.c.thread_id.in_(thread_ids))
        .order_by(alias_table.c.last_seen_at.desc(), alias_table.c.id.desc()),
        ever_managed_threads=select(run_table.c.thread_id)
        .join(connection_table, connection_table.c.run_id == run_table.c.id)
        .where(run_table.c.thread_id.in_(thread_ids))
        .distinct(),
        live_state=select(
            LiveSessionState.__table__.c.session_id,
            LiveSessionState.__table__.c.runtime_meta_json.label("value_json"),
            LiveSessionState.__table__.c.activity_run_id,
            LiveSessionState.__table__.c.activity_asserted_at,
        ).where(
            LiveSessionState.__table__.c.session_id.in_(session_ids),
        ),
    )
    for statement in vars(statements).values():
        statement._generate_cache_key()
    return statements


_MAX_CONTINUATION_CHAIN_DEPTH = 64


# A provider error this close after a wake happened because of the sleep
# (storage_v2_workspace keeps the same window for the timeline row).
_SLEEP_ERROR_AFTER_WAKE_SECONDS = 120


def _sleeps_covering_newest_error(
    connection: Connection,
    *,
    catalogs: Mapping[str, Mapping[str, Any]],
    provider_facts_by_session: Mapping[str, Sequence[Mapping[str, Any]]],
) -> dict[str, list[dict[str, str | None]]]:
    """The machine sleep a session's newest provider error fell in, for sessions whose newest error did.

    One indexed lookup per session that has an API error at all, so a page of
    healthy sessions costs nothing.
    """

    from datetime import timedelta

    from zerg.models.live_store import LiveMachineSleep

    table = LiveMachineSleep.__table__
    covered: dict[str, list[dict[str, str | None]]] = {}
    for session_id, facts in provider_facts_by_session.items():
        errors = [fact for fact in facts if fact.get("kind") == "step.api_error"]
        device_id = str((catalogs.get(session_id) or {}).get("device_id") or "").strip()
        if not errors or not device_id:
            continue
        newest = max(errors, key=lambda fact: (str(fact.get("at") or ""), int(fact.get("source_position") or 0)))
        try:
            at = datetime.fromisoformat(str(newest.get("at")))
        except ValueError:
            continue
        at = at if at.tzinfo is not None else at.replace(tzinfo=UTC)
        row = connection.execute(
            select(table.c.slept_at, table.c.woke_at)
            .where(
                table.c.device_id == device_id,
                table.c.slept_at <= at,
                table.c.woke_at >= at - timedelta(seconds=_SLEEP_ERROR_AFTER_WAKE_SECONDS),
            )
            .order_by(table.c.slept_at.desc())
            .limit(1)
        ).first()
        if row is not None:
            covered[session_id] = [{"slept_at": _encode_datetime(row.slept_at), "woke_at": _encode_datetime(row.woke_at)}]
    return covered


def _resolve_continuation_lineages(
    connection,
    *,
    session_ids: list[str],
    primary_by_session: Mapping[str, Mapping[str, Any]],
    catalogs: Mapping[str, Mapping[str, Any]],
    storage_rows: Mapping[str, Mapping[str, Any]],
) -> dict[str, dict[str, Any]]:
    """Resolve linear ``branch_kind='continuation'`` chains for a batch of sessions.

    Zero extra work on the fast path when no session in the batch is part of a
    continuation chain (no ``branch_kind='continuation'`` parent or child).
    """

    if not session_ids:
        return {}
    thread_tbl = LiveSessionThread.__table__
    tombstone_tbl = LiveSessionTombstone.__table__
    alias_tbl = LiveSessionThreadAlias.__table__
    cat_tbl = LiveSessionCatalog.__table__
    storage_tbl = StorageSession.__table__

    not_tombstoned_thread = ~select(tombstone_tbl.c.session_id).where(tombstone_tbl.c.session_id == thread_tbl.c.session_id).exists()

    # Check if any session in this batch has a non-tombstoned continuation child.
    forward_rows = (
        connection.execute(
            select(thread_tbl.c.parent_session_id, thread_tbl.c.session_id, thread_tbl.c.created_at)
            .where(
                thread_tbl.c.parent_session_id.in_(session_ids),
                thread_tbl.c.branch_kind == "continuation",
                thread_tbl.c.is_primary == 1,
                not_tombstoned_thread,
            )
            .order_by(thread_tbl.c.created_at.desc(), thread_tbl.c.session_id.desc())
        )
        .mappings()
        .all()
    )
    direct_child_by_parent: dict[str, str] = {}
    for row in forward_rows:
        parent_id = str(row["parent_session_id"] or "")
        child_id = str(row["session_id"] or "")
        if parent_id and child_id and parent_id not in direct_child_by_parent:
            direct_child_by_parent[parent_id] = child_id

    involved = [
        sid
        for sid in session_ids
        if sid in direct_child_by_parent
        or (
            primary_by_session.get(sid) is not None
            and str(primary_by_session[sid].get("branch_kind") or "") == "continuation"
            and bool(primary_by_session[sid].get("parent_session_id"))
        )
    ]
    if not involved:
        return {}

    # Cache thread rows by session_id as we walk up/down across chains.
    thread_cache: dict[str, Mapping[str, Any] | None] = {sid: primary_by_session.get(sid) for sid in session_ids}
    child_cache: dict[str, str | None] = {sid: direct_child_by_parent.get(sid) for sid in session_ids}

    def _get_primary_thread(sid: str) -> Mapping[str, Any] | None:
        if sid not in thread_cache:
            row = (
                connection.execute(
                    select(
                        thread_tbl.c.id,
                        thread_tbl.c.session_id,
                        thread_tbl.c.parent_session_id,
                        thread_tbl.c.branch_kind,
                    )
                    .where(
                        thread_tbl.c.session_id == sid,
                        thread_tbl.c.is_primary == 1,
                        not_tombstoned_thread,
                    )
                    .limit(1)
                )
                .mappings()
                .first()
            )
            thread_cache[sid] = row
        return thread_cache[sid]

    def _get_continuation_child(sid: str) -> str | None:
        if sid not in child_cache:
            row = (
                connection.execute(
                    select(thread_tbl.c.session_id)
                    .where(
                        thread_tbl.c.parent_session_id == sid,
                        thread_tbl.c.branch_kind == "continuation",
                        thread_tbl.c.is_primary == 1,
                        not_tombstoned_thread,
                    )
                    .order_by(thread_tbl.c.created_at.desc(), thread_tbl.c.session_id.desc())
                    .limit(1)
                )
                .mappings()
                .first()
            )
            child_cache[sid] = str(row["session_id"]) if row is not None and row["session_id"] else None
        return child_cache[sid]

    tombstone_cache: dict[str, bool] = {}

    def _is_tombstoned(sid: str) -> bool:
        if sid not in tombstone_cache:
            tombstone_cache[sid] = bool(
                connection.execute(select(tombstone_tbl.c.session_id).where(tombstone_tbl.c.session_id == sid).limit(1)).first()
            )
        return tombstone_cache[sid]

    paths_by_session: dict[str, tuple[list[str], list[str]]] = {}
    needed_meta_ids: set[str] = set()
    needed_child_thread_ids: dict[str, str] = {}

    for sid in involved:
        # Walk up ancestors.
        ancestors: list[str] = [sid]
        seen: set[str] = {sid}
        cur = sid
        for _ in range(_MAX_CONTINUATION_CHAIN_DEPTH):
            thread = _get_primary_thread(cur)
            if thread is None or str(thread.get("branch_kind") or "") != "continuation":
                break
            parent_sid = str(thread.get("parent_session_id") or "").strip()
            if not parent_sid or parent_sid in seen or _is_tombstoned(parent_sid):
                break
            seen.add(parent_sid)
            ancestors.append(parent_sid)
            cur = parent_sid
        ancestors.reverse()

        # Walk down descendants to the writable head.
        descendants: list[str] = []
        cur = sid
        for _ in range(_MAX_CONTINUATION_CHAIN_DEPTH):
            child_sid = _get_continuation_child(cur)
            if not child_sid or child_sid in seen:
                break
            seen.add(child_sid)
            descendants.append(child_sid)
            cur = child_sid

        path_ids = ancestors
        chain_ids = ancestors + descendants
        if len(chain_ids) <= 1:
            continue
        paths_by_session[sid] = (path_ids, chain_ids)
        needed_meta_ids.add(chain_ids[0])
        needed_meta_ids.add(chain_ids[-1])
        for child_sid in path_ids[1:]:
            t = _get_primary_thread(child_sid)
            if t is not None and t.get("id"):
                needed_child_thread_ids[str(t["id"])] = child_sid

    if not paths_by_session:
        return {}

    # Batch-fetch forked_from_provider_session_id aliases so workspace knows
    # which continuation segments are native forks vs handoff briefs.
    forked_session_ids: set[str] = set()
    if needed_child_thread_ids:
        alias_rows = (
            connection.execute(
                select(alias_tbl.c.thread_id).where(
                    alias_tbl.c.thread_id.in_(list(needed_child_thread_ids)),
                    alias_tbl.c.alias_kind == "forked_from_provider_session_id",
                )
            )
            .scalars()
            .all()
        )
        for tid in alias_rows:
            mapped_sid = needed_child_thread_ids.get(str(tid))
            if mapped_sid:
                forked_session_ids.add(mapped_sid)

    # Batch-fetch root & head catalog/storage metadata not already loaded.
    missing_meta_ids = [mid for mid in needed_meta_ids if mid not in catalogs or mid not in storage_rows]
    extra_catalogs: dict[str, Mapping[str, Any]] = {}
    extra_storage: dict[str, Mapping[str, Any]] = {}
    if missing_meta_ids:
        extra_catalogs = {
            str(r["session_id"]): r
            for r in connection.execute(
                select(
                    cat_tbl.c.session_id,
                    cat_tbl.c.anchor_title,
                    cat_tbl.c.anchor_title_source,
                    cat_tbl.c.summary_title,
                    cat_tbl.c.first_user_message_preview,
                    cat_tbl.c.device_id,
                    cat_tbl.c.device_name,
                    cat_tbl.c.environment,
                ).where(cat_tbl.c.session_id.in_(missing_meta_ids))
            ).mappings()
        }
        extra_storage = {
            str(r["session_id"]): r
            for r in connection.execute(
                select(
                    storage_tbl.c.session_id,
                    storage_tbl.c.anchor_title,
                    storage_tbl.c.anchor_title_source,
                    storage_tbl.c.summary_title,
                    storage_tbl.c.first_user_message_preview,
                    storage_tbl.c.machine_id,
                    storage_tbl.c.environment,
                ).where(storage_tbl.c.session_id.in_(missing_meta_ids))
            ).mappings()
        }

    def _meta_for(mid: str) -> tuple[Mapping[str, Any], Mapping[str, Any]]:
        return (catalogs.get(mid) or extra_catalogs.get(mid) or {}, storage_rows.get(mid) or extra_storage.get(mid) or {})

    lineages: dict[str, dict[str, Any]] = {}
    for sid, (path_ids, chain_ids) in paths_by_session.items():
        root_id = chain_ids[0]
        head_id = chain_ids[-1]
        root_cat, root_st = _meta_for(root_id)
        head_cat, head_st = _meta_for(head_id)
        root_anchor = root_cat.get("anchor_title") or root_st.get("anchor_title")
        root_anchor_source = root_cat.get("anchor_title_source") or root_st.get("anchor_title_source")
        root_summary = root_cat.get("summary_title") or root_st.get("summary_title")
        root_first = root_cat.get("first_user_message_preview") or root_st.get("first_user_message_preview")
        root_origin_label = (
            root_cat.get("device_name")
            or root_cat.get("device_id")
            or root_st.get("machine_id")
            or root_cat.get("environment")
            or root_st.get("environment")
        )
        head_origin_label = (
            head_cat.get("device_name")
            or head_cat.get("device_id")
            or head_st.get("machine_id")
            or head_cat.get("environment")
            or head_st.get("environment")
        )
        lineages[sid] = {
            "root_session_id": root_id,
            "head_session_id": head_id,
            "path_session_ids": path_ids,
            "chain_session_ids": chain_ids,
            "continuation_count": len(chain_ids),
            "forked_session_ids": [pid for pid in path_ids[1:] if pid in forked_session_ids],
            "root_anchor_title": _truncate_utf8(str(root_anchor), 255) if root_anchor else None,
            "root_anchor_title_source": str(root_anchor_source) if root_anchor_source else None,
            "root_summary_title": _truncate_utf8(str(root_summary), 255) if root_summary else None,
            "root_first_user_message_preview": _truncate_utf8(str(root_first), 384) if root_first else None,
            "root_origin_label": str(root_origin_label) if root_origin_label else None,
            "head_origin_label": str(head_origin_label) if head_origin_label else None,
        }
    return lineages


def _assemble_session_facts(
    connection,
    *,
    session_ids: list[str],
    observed_at: datetime,
    compact: bool,
) -> list[dict[str, Any]]:
    """Bulk-load response-relevant session facts without presentation inference."""

    if not session_ids:
        return []
    statements = _session_fact_statements()
    tombstoned_session_ids = {
        str(row["session_id"]) for row in connection.execute(statements.tombstoned, {"session_ids": list(session_ids)}).mappings()
    }
    session_ids = [session_id for session_id in session_ids if session_id not in tombstoned_session_ids]
    if not session_ids:
        return []
    by_session = {"session_ids": session_ids}

    catalogs = {str(row["session_id"]): row for row in connection.execute(statements.catalogs, by_session).mappings()}
    cards = {str(row["session_id"]): row for row in connection.execute(statements.cards, by_session).mappings()}
    storage_rows = {str(row["session_id"]): row for row in connection.execute(statements.storage, by_session).mappings()}
    owner_by_session = {
        str(row["session_id"]): int(row["owner_id"])
        for row in connection.execute(statements.owners, by_session).mappings()
        if row["owner_id"] is not None
    }
    for session_id, row in storage_rows.items():
        if row.get("owner_id") is not None:
            owner_by_session.setdefault(session_id, int(row["owner_id"]))
    missing_launch_owner_ids = [session_id for session_id in catalogs if session_id not in owner_by_session]
    if missing_launch_owner_ids:
        launch_owners_by_session: dict[str, set[int]] = {}
        for row in connection.execute(statements.launch_owners, {"launch_owner_session_ids": missing_launch_owner_ids}).mappings():
            if row["owner_id"] is not None:
                launch_owners_by_session.setdefault(str(row["session_id"]), set()).add(int(row["owner_id"]))
        for session_id, owners in launch_owners_by_session.items():
            if len(owners) == 1:
                owner_by_session.setdefault(session_id, next(iter(owners)))
    missing_console_owner_ids = [
        session_id for session_id, row in catalogs.items() if session_id not in owner_by_session and row.get("origin_kind") == "console"
    ]
    if missing_console_owner_ids:
        keys = [f"console_session_create.v1:{session_id}" for session_id in missing_console_owner_ids]
        for row in connection.execute(statements.console_owners, {"outbox_keys": keys}).mappings():
            if row["owner_id"] is not None:
                owner_by_session[str(row["idempotency_key"]).rsplit(":", 1)[-1]] = int(row["owner_id"])
    for session_id, row in storage_rows.items():
        catalogs[session_id] = _merge_storage_catalog_row(row, catalogs.get(session_id))
        cards[session_id] = _storage_card_compat_row(row)
    # `source_revision` is the newest raw commit the render is expected to cover,
    # so it is read only from raw objects that carry a live render object. A
    # raw-only envelope (Cursor's transcript projection) declares that it has no
    # render to attach; counting its commit would call the render "behind" a
    # source it never covers, permanently. `last_append_at` still sees every
    # append: that is when bytes arrived, whatever renders them.
    raw_transcript_by_session = _raw_transcript_heads(connection, session_ids)
    current_render_ids = [
        str(row["current_render_generation"]) for row in storage_rows.values() if row.get("current_render_generation") is not None
    ]
    render_revision_by_generation = {
        str(row["generation_id"]): int(row["commit_seq"])
        for row in connection.execute(statements.render_revisions, {"render_generation_ids": current_render_ids}).mappings()
    }
    runtime_by_session: dict[str, Any] = {}
    for row in connection.execute(statements.runtime, by_session).mappings():
        runtime_by_session.setdefault(str(row["session_id"]), row)
    readiness_by_session = {
        str(row["session_id"]): row
        for row in connection.execute(statements.readiness, by_session).mappings()
        if _as_aware_utc(row["expires_at"]) is None or _as_aware_utc(row["expires_at"]) > observed_at
    }
    pending_interaction_by_session: dict[str, Any] = {}
    for row in connection.execute(statements.pending_interactions, {**by_session, "observed_at": observed_at}).mappings():
        pending_interaction_by_session.setdefault(str(row["session_id"]), row)

    device_ids = {str(row.get("device_id") or "").strip() for row in catalogs.values() if str(row.get("device_id") or "").strip()}
    heartbeat_by_device: dict[str, Any] = {}
    if device_ids:
        # A machine can accumulate tens of thousands of heartbeat receipts.
        # Fetching all of them and retaining the first row made every timeline
        # snapshot proportional to heartbeat history and triggered an SSE retry
        # storm once the query crossed the catalog client's deadline. Resolve
        # the latest timestamp and deterministic id tie-break inside SQLite so
        # the response remains bounded to one row per requested device.
        # One index seek per device: the newest receipt, id breaking ties, read
        # backwards off (device_id, received_at) with rowid as its last key.
        # GROUP BY device_id with max(received_at) walked every index entry
        # for the requested devices instead, ~180k for one busy machine on the
        # dogfood catalog, 21 ms of every timeline read.
        for device_id in sorted(device_ids):
            row = connection.execute(statements.latest_heartbeat, {"device_id": device_id}).mappings().first()
            if row is not None:
                heartbeat_by_device[str(row["device_id"])] = row

    thread_rows = list(connection.execute(statements.threads, by_session).mappings())
    threads_by_session: dict[str, list[Any]] = {}
    for row in thread_rows:
        threads_by_session.setdefault(str(row["session_id"]), []).append(row)
    primary_by_session: dict[str, Any] = {}
    for session_id, rows in threads_by_session.items():
        requested = catalogs.get(session_id, {}).get("primary_thread_id")
        primary_by_session[session_id] = next(
            (row for row in rows if requested is not None and str(row["id"]) == str(requested)),
            next((row for row in rows if int(row["is_primary"] or 0) == 1), rows[0]),
        )

    thread_ids = [str(row["id"]) for row in primary_by_session.values()]
    latest_run_by_thread: dict[str, Any] = {}
    if thread_ids:
        for row in connection.execute(statements.runs, {"thread_ids": thread_ids}).mappings():
            latest_run_by_thread.setdefault(str(row["thread_id"]), row)
    run_ids = [str(row["id"]) for row in latest_run_by_thread.values()]
    connections_by_run: dict[str, list[Any]] = {}
    if run_ids:
        for row in connection.execute(statements.connections, {"run_ids": run_ids}).mappings():
            connections_by_run.setdefault(str(row["run_id"]), []).append(row)

    console_turn_by_session: dict[str, Any] = {}
    turn_priority = {"queued": 1, "starting": 2, "active": 3, "draining": 4}
    for row in connection.execute(statements.console_turns, by_session).mappings():
        session_id = str(row["session_id"])
        current = console_turn_by_session.get(session_id)
        if current is None or turn_priority[str(row["state"])] > turn_priority[str(current["state"])]:
            console_turn_by_session[session_id] = row

    console_session_ids = [
        session_id
        for session_id in session_ids
        if (
            str(catalogs.get(session_id, {}).get("origin_kind") or "").strip().lower() == "console"
            or catalogs.get(session_id, {}).get("last_console_result_at") is not None
            or session_id in console_turn_by_session
            or (
                (primary_thread := primary_by_session.get(session_id)) is not None
                and (latest_run := latest_run_by_thread.get(str(primary_thread["id"]))) is not None
                and str(latest_run.get("launch_origin") or "") == "console_turn"
            )
        )
    ]
    console_prompt_by_session: dict[str, str] = {}
    if console_session_ids:
        for row in connection.execute(statements.console_prompts, {"console_session_ids": console_session_ids}).mappings():
            prompt = str(row["console_prompt_preview"] or "").strip()
            if prompt:
                console_prompt_by_session[str(row["session_id"])] = _truncate_utf8(prompt, 2_000)

    control_leases_by_session: dict[str, list[Any]] = {}
    live_preview_by_session: dict[str, Any] = {}
    if not compact:
        for row in connection.execute(statements.control_leases, by_session).mappings():
            control_leases_by_session.setdefault(str(row["session_id"]), []).append(row)
        live_preview_by_session = {
            str(row["session_id"]): row for row in connection.execute(statements.live_previews, by_session).mappings()
        }

    provider_alias_by_thread: dict[str, Any] = {}
    source_alias_by_thread: dict[str, Any] = {}
    ever_managed_threads: set[str] = set()
    if thread_ids:
        for row in connection.execute(statements.aliases, {"thread_ids": thread_ids}).mappings():
            target = provider_alias_by_thread if row["alias_kind"] == "provider_session_id" else source_alias_by_thread
            if row["alias_kind"] in {"provider_session_id", "source_path"}:
                target.setdefault(str(row["thread_id"]), row)
        if not compact:
            ever_managed_threads = {str(row[0]) for row in connection.execute(statements.ever_managed_threads, {"thread_ids": thread_ids})}

    runtime_meta_by_session: dict[str, dict[str, Any]] = {}
    activity_asserted_by_session: dict[str, tuple[str | None, Any]] = {}
    for row in connection.execute(statements.live_state, by_session).mappings():
        sid = str(row["session_id"])
        if row["activity_asserted_at"] is not None:
            activity_asserted_by_session[sid] = (
                str(row["activity_run_id"]) if row["activity_run_id"] is not None else None,
                row["activity_asserted_at"],
            )
        raw_meta = row["value_json"]
        if raw_meta is not None:
            try:
                decoded = json.loads(raw_meta)
            except (TypeError, ValueError, json.JSONDecodeError):
                decoded = None
            if isinstance(decoded, dict):
                runtime_meta_by_session[sid] = decoded

    if not compact:
        provider_facts_by_session = _latest_provider_facts_by_session(connection, session_ids=session_ids)
    else:
        open_compact_session_ids = []
        for sid in session_ids:
            catalog_row = catalogs.get(sid)
            if catalog_row is None:
                continue
            primary_thread = primary_by_session.get(sid)
            tid = str(primary_thread["id"]) if primary_thread is not None else None
            latest_run = latest_run_by_thread.get(tid) if tid is not None else None
            rid = str(latest_run["id"]) if latest_run is not None else None
            if (
                catalog_row.get("ended_at") is None
                or (latest_run is not None and latest_run.get("ended_at") is None)
                or (latest_run is not None and str(latest_run.get("launch_origin") or "") == "console_turn")
                or bool(connections_by_run.get(rid))
            ):
                open_compact_session_ids.append(sid)
        provider_facts_by_session = _latest_provider_facts_by_session(
            connection,
            session_ids=open_compact_session_ids,
            limits=_COMPACT_DELEGATION_PROVIDER_FACT_LIMITS,
        )

    sleeps_by_session = _sleeps_covering_newest_error(connection, catalogs=catalogs, provider_facts_by_session=provider_facts_by_session)

    result: list[dict[str, Any]] = []
    continuation_lineage_by_session = _resolve_continuation_lineages(
        connection,
        session_ids=session_ids,
        primary_by_session=primary_by_session,
        catalogs=catalogs,
        storage_rows=storage_rows,
    )
    for session_id in session_ids:
        catalog = catalogs.get(session_id)
        card = cards.get(session_id)
        if catalog is None:
            continue
        primary_thread = primary_by_session.get(session_id)
        thread_id = str(primary_thread["id"]) if primary_thread is not None else None
        latest_run = latest_run_by_thread.get(thread_id) if thread_id is not None else None
        run_id = str(latest_run["id"]) if latest_run is not None else None
        result.append(
            {
                "owner_id": owner_by_session.get(session_id),
                "catalog": _row_dto(catalog, fields=_CATALOG_FIELDS, text_limits=_CATALOG_TEXT_LIMITS),
                "card": _row_dto(card, fields=_CARD_FIELDS, text_limits=_CARD_TEXT_LIMITS),
                "continuation_lineage": continuation_lineage_by_session.get(session_id),
                "transcript_coordinates": (
                    {
                        "source_revision": (
                            int(raw_transcript_by_session[session_id]["source_revision"])
                            if raw_transcript_by_session.get(session_id, {}).get("source_revision") is not None
                            else None
                        ),
                        "durable_revision": int(storage_rows[session_id]["commit_seq"]),
                        "transcript_revision": int(storage_rows[session_id]["transcript_revision"] or 0),
                        "render_revision": render_revision_by_generation.get(str(storage_rows[session_id]["current_render_generation"])),
                        "last_append_at": _encode_datetime(raw_transcript_by_session[session_id]["last_append_at"])
                        if session_id in raw_transcript_by_session
                        else None,
                    }
                    if session_id in storage_rows
                    else None
                ),
                "runtime": _runtime_dto(runtime_by_session.get(session_id), compact=compact),
                "pending_interaction": (
                    _interaction_dto(SimpleNamespace(**pending_interaction_by_session[session_id]))
                    if session_id in pending_interaction_by_session
                    else None
                ),
                "machine_heartbeat": _row_dto(
                    heartbeat_by_device.get(str(catalog.get("device_id") or "")),
                    fields=frozenset({"device_id", "received_at", "is_offline"}),
                ),
                "readiness": _row_dto(
                    readiness_by_session.get(session_id),
                    fields=_READINESS_FIELDS,
                    text_limits={"error_message": 256},
                ),
                "primary_thread": _row_dto(primary_thread, fields=_THREAD_FIELDS),
                "latest_run": _row_dto(latest_run, fields=_RUN_FIELDS, text_limits=_RUN_TEXT_LIMITS),
                "connections": [
                    _row_dto(row, fields=_CONNECTION_FIELDS, text_limits=_CONNECTION_TEXT_LIMITS)
                    for row in _bounded_connections(connections_by_run.get(run_id, []), observed_at=observed_at)
                ],
                "console_prompt_preview": console_prompt_by_session.get(session_id),
                "latest_console_turn": _row_dto(
                    console_turn_by_session.get(session_id),
                    fields=frozenset({"id", "session_id", "thread_id", "run_id", "state", "origin", "created_at", "updated_at"}),
                ),
                "runtime_meta": runtime_meta_by_session.get(session_id),
                "activity_asserted_at": (
                    _encode_datetime(asserted_pair[1])
                    if (asserted_pair := activity_asserted_by_session.get(session_id)) is not None
                    and (asserted_pair[0] is None or run_id is None or asserted_pair[0] == run_id)
                    else None
                ),
                **(
                    {
                        "control_leases": [
                            _row_dto(row, fields=_CONTROL_LEASE_FIELDS, text_limits=_CONTROL_LEASE_TEXT_LIMITS)
                            for row in control_leases_by_session.get(session_id, [])
                        ],
                        "live_preview": _row_dto(
                            live_preview_by_session.get(session_id),
                            fields=_LIVE_PREVIEW_FIELDS,
                            text_limits=_LIVE_PREVIEW_TEXT_LIMITS,
                        ),
                        "provider_facts": [
                            *provider_facts_by_session.get(session_id, []),
                            *runtime_failure_facts(runtime_meta_by_session.get(session_id)),
                        ],
                    }
                    if not compact
                    else (
                        {"provider_facts": facts}
                        if (
                            facts := [
                                *provider_facts_by_session.get(session_id, []),
                                *runtime_failure_facts(runtime_meta_by_session.get(session_id)),
                            ]
                        )
                        else {}
                    )
                ),
                **({"machine_sleeps": sleeps_by_session[session_id]} if session_id in sleeps_by_session else {}),
                "provider_alias": (
                    _truncate_utf8(str(provider_alias_by_thread[thread_id]["alias_value"]), 512)
                    if not compact and thread_id in provider_alias_by_thread
                    else None
                ),
                "resume": (
                    {
                        "provider_session_id": (
                            _truncate_utf8(str(provider_alias_by_thread[thread_id]["alias_value"]), 512)
                            if thread_id in provider_alias_by_thread
                            else None
                        ),
                        "source_path": (
                            _truncate_utf8(str(source_alias_by_thread[thread_id]["alias_value"]), 4096)
                            if thread_id in source_alias_by_thread
                            else None
                        ),
                        "ever_managed": thread_id in ever_managed_threads if not compact else False,
                    }
                    if thread_id is not None
                    else None
                ),
            }
        )
    return result


_CATALOG_TEXT_LIMITS = {
    # JSON (storage_v2.turn_state); bounded at the source, never cut here.
    "turn_state": 65_536,
    "provider": 64,
    "environment": 32,
    "project": 255,
    "device_id": 255,
    "device_name": 255,
    "cwd": 512,
    "git_repo": 512,
    "git_branch": 255,
    "summary": 768,
    "summary_title": 255,
    "anchor_title": 255,
    "title_last_error": 128,
    "first_user_message_preview": 384,
}

_CARD_TEXT_LIMITS = {
    "summary_title": 255,
    "first_user_message_preview": 384,
    "archive_state": 32,
    "origin_kind": 64,
    "launch_actor": 32,
    "launch_surface": 32,
}

_CATALOG_FIELDS = frozenset(
    {
        "session_id",
        "provider",
        "environment",
        "project",
        "device_id",
        "device_name",
        "cwd",
        "git_repo",
        "git_branch",
        "started_at",
        "ended_at",
        "closed_at",
        "close_reason",
        "last_activity_at",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "summary",
        "summary_title",
        "anchor_title",
        "anchor_title_source",
        "title_retry_at",
        "title_last_error",
        "first_user_message_preview",
        "transcript_revision",
        "summary_revision",
        "last_console_result_at",
        "last_console_result_outcome",
        "last_read_at",
        "done_at",
        "last_user_input_at",
        "turn_state",
        "primary_thread_id",
        "notification_muted",
        "origin_kind",
        "hidden_from_default_timeline",
        "user_hidden_from_timeline",
        "user_hidden_at",
        "launch_actor",
        "launch_surface",
        "permission_mode",
        # Callers deciding what a session may do need to know whether the
        # posture above was recorded or merely defaulted.
        "permission_mode_source",
    }
)

_CARD_FIELDS = frozenset(
    {
        "session_id",
        "last_activity_at",
        "summary_title",
        "first_user_message_preview",
        "user_messages",
        "assistant_messages",
        "tool_calls",
        "transcript_revision",
        "archive_state",
    }
)

_RUNTIME_FIELDS = frozenset(
    {
        "runtime_key",
        "session_id",
        "thread_id",
        "run_id",
        "provider",
        "device_id",
        "phase",
        "phase_source",
        "active_tool",
        "phase_started_at",
        "execution_started_at",
        "last_runtime_signal_at",
        "last_progress_at",
        "last_live_at",
        # What the activity lease reads when the provider has gone quiet: a
        # hook provider states its phase once and says nothing for the length
        # of a tool call, so the observation above ages while the session runs.
        "last_asserted_at",
        "timeline_anchor_at",
        "freshness_expires_at",
        "terminal_state",
        "terminal_reason",
        "terminal_source",
        "terminal_at",
        "pending_interaction_id",
        "pending_interaction_kind",
        "pending_interaction_opened_at",
        "pending_interaction_updated_at",
        "pending_interaction_projection_json",
        "pending_interaction_can_respond",
        "runtime_version",
        "updated_at",
    }
)

_READINESS_FIELDS = frozenset(
    {
        "session_id",
        "owner_id",
        "client_request_id",
        "provider",
        "device_id",
        "machine_id",
        "project",
        "execution_lifetime",
        "state",
        "command_id",
        "error_code",
        "error_message",
        "expires_at",
        "created_at",
        "updated_at",
    }
)

_THREAD_FIELDS = frozenset(
    {
        "id",
        "session_id",
        "provider",
        "device_id",
        "cwd",
        "provider_config_json",
        "parent_thread_id",
        "parent_session_id",
        "parent_event_id",
        "branch_kind",
        "origin_kind",
        "hidden_from_default_timeline",
        "is_primary",
        "created_at",
        "updated_at",
    }
)

_RUN_FIELDS = frozenset(
    {
        "id",
        "thread_id",
        "provider",
        "host_id",
        "boot_id",
        "pid",
        "process_start_time",
        "cwd",
        "launch_origin",
        "started_at",
        "ended_at",
        "exit_status",
    }
)

_CONNECTION_FIELDS = frozenset(
    {
        "id",
        "run_id",
        "adapter_connection_id",
        "lease_generation",
        "control_plane",
        "acquisition_kind",
        "state",
        "device_id",
        "can_send_input",
        "can_interrupt",
        "can_terminate",
        "can_tail_output",
        "can_resume",
        "acquired_at",
        "released_at",
        "last_health_at",
    }
)

_CONTROL_LEASE_FIELDS = frozenset(
    {
        "id",
        "session_id",
        "provider",
        "device_id",
        "machine_id",
        "state",
        "sequence",
        "heartbeat_at",
        "payload_json",
        "updated_at",
    }
)

_LIVE_PREVIEW_FIELDS = frozenset(
    {
        "session_id",
        "thread_id",
        "turn_key",
        "seq",
        "preview_text",
        "provisional_cursor",
        "provisional_complete",
        "event_origin",
        "preview_observed_at",
        "preview_updated_at",
        "source",
        "last_observation_id",
        "superseded_at",
    }
)

_RUNTIME_TEXT_LIMITS = {
    "runtime_key": 255,
    "provider": 64,
    "device_id": 255,
    "phase": 32,
    "phase_source": 32,
    "active_tool": 128,
    "terminal_state": 32,
    "terminal_reason": 64,
    "terminal_source": 64,
    "pending_interaction_id": 255,
    "pending_interaction_kind": 32,
}

_RUN_TEXT_LIMITS = {
    "provider": 64,
    "host_id": 255,
    "boot_id": 64,
    "cwd": 512,
    "launch_origin": 32,
    "exit_status": 64,
}

_CONNECTION_TEXT_LIMITS = {
    "control_plane": 64,
    "acquisition_kind": 32,
    "state": 32,
    "device_id": 255,
}

_CONTROL_LEASE_TEXT_LIMITS = {
    "provider": 64,
    "device_id": 255,
    "machine_id": 255,
    "state": 32,
    "payload_json": 2048,
}

_LIVE_PREVIEW_TEXT_LIMITS = {
    "thread_id": 255,
    "turn_key": 512,
    "preview_text": 8_192,
    "provisional_cursor": 512,
    "event_origin": 32,
    "source": 128,
    "last_observation_id": 512,
}


def _machine_health_heartbeat_dto(row) -> dict[str, Any]:
    result = _row_dto(row, fields=_MACHINE_HEALTH_HEARTBEAT_FIELDS)
    assert result is not None
    raw = _decode_json_object(row.get("raw_json"))
    projected_raw = {key: raw[key] for key in _MACHINE_HEALTH_RAW_FIELDS if key in raw}
    encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        projected_raw.pop("archive_backlog", None)
        encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        projected_raw["history_import"] = {"state": "unavailable"}
        encoded_raw = json.dumps(projected_raw, separators=(",", ":"), sort_keys=True)
    if len(encoded_raw.encode("utf-8")) > _MACHINE_HEALTH_RAW_MAX_BYTES:
        encoded_raw = "{}"
    assert len(encoded_raw.encode("utf-8")) <= _MACHINE_HEALTH_RAW_MAX_BYTES
    result["raw_json"] = encoded_raw
    return result


def _runtime_dto(row, *, compact: bool) -> dict[str, Any] | None:
    result = _row_dto(row, fields=_RUNTIME_FIELDS, text_limits=_RUNTIME_TEXT_LIMITS)
    if result is not None:
        result["pending_interaction_projection_json"] = _bounded_pause_projection(
            result.get("pending_interaction_projection_json"),
            compact=compact,
        )
    return result


def _bounded_connections(rows: list[Any], *, observed_at: datetime) -> list[Any]:
    state_priority = {"attached": 5, "degraded": 4, "detached": 3, "released": 2, "ended": 1}

    def key(row) -> tuple[Any, ...]:
        state = str(row["state"] or "")
        last_health = _as_aware_utc(row["last_health_at"])
        if state in {"attached", "degraded"} and (last_health is None or observed_at - last_health > _CONTROL_LEASE_TTL):
            state = "detached"
        capabilities = sum(bool(row[field]) for field in ("can_send_input", "can_interrupt", "can_terminate", "can_tail_output"))
        return (
            state_priority.get(state, 0),
            capabilities,
            last_health or datetime.min.replace(tzinfo=UTC),
            int(row["id"] or 0),
        )

    return sorted(rows, key=key, reverse=True)[:SESSION_CONNECTION_LIMIT]


def _heartbeat_request_sha256(
    *,
    heartbeat: dict[str, Any],
    managed_leases: list[dict[str, Any]],
    managed_leases_present: bool,
    owner_id: int | None,
) -> str:
    payload = {
        "heartbeat": _jsonable_catalog_value(heartbeat),
        "managed_leases": _jsonable_catalog_value(managed_leases),
        "managed_leases_present": managed_leases_present,
        "owner_id": owner_id,
    }
    encoded = json.dumps(payload, sort_keys=True, separators=(",", ":")).encode("utf-8")
    return hashlib.sha256(encoded).hexdigest()


def _live_control_grant_payload(grant: Any) -> dict[str, Any]:
    return {
        "connection_id": grant.connection_id,
        "catalog_connection_id": int(grant.catalog_connection_id),
        "run_id": str(grant.run_id),
        "lease_generation": str(grant.lease_generation),
        "identity_source": str(grant.identity_source),
    }


def _stored_live_control_grant_matches(stored: dict[str, Any], current: dict[str, Any]) -> bool:
    connection_id = stored.get("connection_id")
    catalog_connection_id = stored.get("catalog_connection_id")
    identity_source = str(stored.get("identity_source") or "").strip()
    if catalog_connection_id is None and isinstance(connection_id, int):
        catalog_connection_id = connection_id
        identity_source = "legacy_synthetic"
    return bool(
        isinstance(catalog_connection_id, int)
        and catalog_connection_id == current["catalog_connection_id"]
        and str(connection_id) == str(current["connection_id"])
        and str(stored.get("run_id") or "") == current["run_id"]
        and str(stored.get("lease_generation") or "") == current["lease_generation"]
        and identity_source == current["identity_source"]
    )
