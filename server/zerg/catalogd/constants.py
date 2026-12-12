"""Shared catalog constants, direct-read helpers, and one-time startup repairs.

The catalog daemon itself runs in Rust (`longhouse-catalogd`). This module holds
only the wire-contract constants and small direct-DB helpers still referenced by
the Python API server and startup supervisor.
"""

from __future__ import annotations

import hashlib
import json
import os
from datetime import UTC
from datetime import datetime
from typing import Any
from uuid import NAMESPACE_URL
from uuid import uuid5

from sqlalchemy import func
from sqlalchemy import insert
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy import update

from zerg.catalogd.models import ProjectorState
from zerg.catalogd.models import RenderGeneration
from zerg.catalogd.models import RenderObject
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import StorageSession
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveArchiveOutbox
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility

SOURCE_RESUME_MAX_SOURCES = 64
MAX_RAW_LOCATOR_BYTES = 1024
MAX_VALUE_JSON_BYTES = 4096

SEMANTIC_PROJECTOR_ID = "semantic-v2"
EMBEDDING_PROJECTOR_ID = "embeddings-5090578d9565-256d-p3"
KNOWN_PROJECTORS = ("search-v2", SEMANTIC_PROJECTOR_ID, EMBEDDING_PROJECTOR_ID)

RETRIED_OUTCOMES = ("error", "too_large")
REVISION_BOUND_OUTCOMES = ("match", "mismatch", "revision_skew", "host_rendered")
UNWITNESSED_OUTCOMES = ("no_witness", "raw_only")

RETRYABLE_TITLE_ROW_ERRORS = (
    "timeout",
    "timed out",
    "429",
    "rate limit",
    "rate_limit",
    "502",
    "503",
    "504",
    "connection",
    "temporarily unavailable",
)


def storage_projectors_for_provider(provider: str | None) -> tuple[str, ...]:
    """Return only the derived ledgers that can do work for one provider."""

    downstream = ("search-v2", EMBEDDING_PROJECTOR_ID)
    return (SEMANTIC_PROJECTOR_ID, *downstream) if str(provider or "").strip().lower() == "claude" else downstream


def _as_aware_utc(value: datetime | str | None) -> datetime | None:
    if value is None:
        return None
    if isinstance(value, datetime):
        return value.replace(tzinfo=UTC) if value.tzinfo is None else value.astimezone(UTC)
    if isinstance(value, str):
        raw = value.strip()
        if not raw:
            return None
        try:
            parsed = datetime.fromisoformat(raw.replace("Z", "+00:00"))
        except ValueError:
            return None
        return parsed.replace(tzinfo=UTC) if parsed.tzinfo is None else parsed.astimezone(UTC)
    return None


def _iso_utc(value: datetime | str | None) -> str | None:
    aware = _as_aware_utc(value)
    return aware.isoformat().replace("+00:00", "Z") if aware is not None else None


def resolve_session_owner_id(connection: Any, *, session_id: str) -> str | None:
    """Resolve the durable owner binding for one session, or None when unbound."""

    live_owner = connection.execute(select(LiveSession.owner_id).where(LiveSession.session_id == session_id)).scalar_one_or_none()
    if live_owner is not None:
        return str(live_owner)
    storage_owner = connection.execute(select(StorageSession.owner_id).where(StorageSession.session_id == session_id)).scalar_one_or_none()
    if storage_owner is not None:
        return str(storage_owner)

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


def session_explicitly_belongs_to_owner(connection: Any, *, session_id: str, owner_id: int) -> bool:
    """Fail closed unless a durable row explicitly binds the session owner."""

    owner_exists = connection.execute(select(LiveUser.id).where(LiveUser.id == owner_id, LiveUser.is_active.is_(True))).scalar_one_or_none()
    if owner_exists is None:
        return False
    return resolve_session_owner_id(connection, session_id=session_id) == str(owner_id)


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
    heads: list[dict[str, Any]] = []
    for conn in rows:
        if conn.get("control_observed_at") is None or conn.get("released_at") is not None:
            continue
        conn_id = str(conn.get("adapter_connection_id") or "").strip()
        gen = str(conn.get("lease_generation") or "").strip()
        run_id = str(conn.get("run_id") or "").strip()
        ttl_ms = conn.get("control_lease_ttl_ms")
        if not (conn_id and gen and run_id) or type(ttl_ms) is not int or ttl_ms <= 0:
            continue
        granted_ops: list[str] = []
        raw_ops = conn.get("control_granted_ops_json")
        if isinstance(raw_ops, str) and raw_ops:
            try:
                parsed_ops = json.loads(raw_ops)
                if isinstance(parsed_ops, list):
                    granted_ops = parsed_ops
            except (TypeError, ValueError):
                granted_ops = []
        term = conn.get("control_terminal_attached")
        value: dict[str, Any] = {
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
                "value": value,
                "valid_until": _iso_utc(conn.get("control_valid_until")),
                "updated_commit_seq": 0,
                "received_at": _iso_utc(conn.get("control_observed_at")),
            }
        )
    return heads


def _advance_commit_seq(connection: Any, at: datetime) -> int:
    from zerg.catalogd.schema import catalog_meta

    return int(
        connection.execute(
            update(catalog_meta)
            .where(catalog_meta.c.singleton == 1)
            .values(commit_seq=catalog_meta.c.commit_seq + 1, updated_at=at.isoformat())
            .returning(catalog_meta.c.commit_seq)
        ).scalar_one()
    )


def _without_retired_sessions(connection: Any, session_ids: set[str]) -> set[str]:
    if not session_ids:
        return session_ids
    storage_table = StorageSession.__table__
    retired = {
        str(row[0])
        for row in connection.execute(
            select(storage_table.c.session_id).where(
                storage_table.c.session_id.in_(sorted(session_ids)),
                or_(storage_table.c.raw_state == "retired", storage_table.c.render_state == "retired"),
            )
        ).all()
    }
    return session_ids - retired


def _opaque_source_ids_for_path(source_path: str) -> tuple[str, ...]:
    if not source_path or not os.path.isabs(source_path):
        return ()
    identities: list[str] = []
    for candidate in (source_path, os.path.normpath(source_path)):
        identity = f"path-sha256:{hashlib.sha256(candidate.encode()).hexdigest()}"
        if identity not in identities:
            identities.append(identity)
    return tuple(identities)


_SESSIONS_BY_SOURCE_ID = text(
    """
    SELECT DISTINCT r.session_id
    FROM raw_objects AS r INDEXED BY ix_raw_objects_machine_source
    CROSS JOIN sessions AS s ON s.session_id = r.session_id
    WHERE r.machine_id = :machine_id
      AND r.provider = :provider
      AND r.opaque_source_id = :opaque_source_id
      AND s.owner_id = :owner_id
      AND s.machine_id = :machine_id
      AND s.provider = :provider
      AND s.raw_state != 'retired'
      AND s.render_state != 'retired'
    """
)


def _resolve_session_id_by_source_id(
    connection: Any,
    *,
    provider: str,
    opaque_source_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    if owner_id is None or not opaque_source_id:
        return None
    rows = connection.execute(
        _SESSIONS_BY_SOURCE_ID,
        {
            "provider": provider,
            "opaque_source_id": opaque_source_id,
            "owner_id": str(owner_id),
            "machine_id": machine_id,
        },
    ).all()
    return str(rows[0][0]) if len(rows) == 1 else None


def _resolve_session_id_by_provider_session_id(
    connection: Any,
    *,
    provider: str,
    provider_session_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    if owner_id is None or not provider_session_id:
        return None
    alias_table = LiveSessionThreadAlias.__table__
    thread_table = LiveSessionThread.__table__
    storage_table = StorageSession.__table__
    live_table = LiveSession.__table__
    session_key = thread_table.c.session_id
    scope_exists = or_(
        select(storage_table.c.session_id)
        .where(
            storage_table.c.session_id == session_key,
            storage_table.c.owner_id == str(owner_id),
            storage_table.c.machine_id == machine_id,
        )
        .exists(),
        select(live_table.c.session_id)
        .where(
            live_table.c.session_id == session_key,
            live_table.c.owner_id == str(owner_id),
            live_table.c.machine_id == machine_id,
        )
        .exists(),
    )
    session_ids = {
        str(row[0])
        for row in connection.execute(
            select(thread_table.c.session_id)
            .select_from(alias_table.join(thread_table, thread_table.c.id == alias_table.c.thread_id))
            .where(
                alias_table.c.provider == provider,
                alias_table.c.alias_kind == "provider_session_id",
                alias_table.c.alias_value == provider_session_id,
                scope_exists,
            )
            .distinct()
        ).all()
    }
    session_ids.update(
        str(row[0])
        for row in connection.execute(
            select(storage_table.c.session_id).where(
                storage_table.c.provider_session_id == provider_session_id,
                storage_table.c.owner_id == str(owner_id),
                storage_table.c.machine_id == machine_id,
                storage_table.c.provider == provider,
            )
        ).all()
    )
    if provider.strip().lower() == "opencode":
        fact_table = SessionProviderFact.__table__
        fact_rows = connection.execute(
            select(fact_table.c.session_id)
            .select_from(fact_table.join(storage_table, storage_table.c.session_id == fact_table.c.session_id))
            .where(
                fact_table.c.kind == "delegation.spawn",
                fact_table.c.payload_json.contains(f'"parentSessionId":"{provider_session_id}"', autoescape=True),
                storage_table.c.owner_id == str(owner_id),
                storage_table.c.machine_id == machine_id,
                storage_table.c.provider == provider,
            )
            .distinct()
        ).all()
        session_ids.update(str(row[0]) for row in fact_rows)
    session_ids = _without_retired_sessions(connection, session_ids)
    return next(iter(session_ids)) if len(session_ids) == 1 else None


def _resolve_session_id_by_source_path(
    connection: Any,
    *,
    provider: str,
    source_path: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    if owner_id is None or not source_path or not os.path.isabs(source_path):
        return None
    path_values = (source_path, os.path.normpath(source_path))
    opaque_ids = _opaque_source_ids_for_path(source_path)
    if not opaque_ids:
        return None
    session_ids: set[str] = set()
    alias_table = LiveSessionThreadAlias.__table__
    thread_table = LiveSessionThread.__table__
    storage_table = StorageSession.__table__
    live_table = LiveSession.__table__
    session_key = thread_table.c.session_id
    scope = or_(
        select(storage_table.c.session_id)
        .where(
            storage_table.c.session_id == session_key,
            storage_table.c.owner_id == str(owner_id),
            storage_table.c.machine_id == machine_id,
        )
        .exists(),
        select(live_table.c.session_id)
        .where(
            live_table.c.session_id == session_key,
            live_table.c.owner_id == str(owner_id),
            live_table.c.machine_id == machine_id,
        )
        .exists(),
    )
    session_ids.update(
        str(row[0])
        for row in connection.execute(
            select(thread_table.c.session_id)
            .select_from(alias_table.join(thread_table, thread_table.c.id == alias_table.c.thread_id))
            .where(alias_table.c.provider == provider)
            .where(alias_table.c.alias_kind == "source_path")
            .where(alias_table.c.alias_value.in_(path_values))
            .where(scope)
            .distinct()
        ).all()
    )
    for opaque_source_id in opaque_ids:
        resolved = _resolve_session_id_by_source_id(
            connection,
            provider=provider,
            opaque_source_id=opaque_source_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if resolved is not None:
            session_ids.add(resolved)
    session_ids = _without_retired_sessions(connection, session_ids)
    return next(iter(session_ids)) if len(session_ids) == 1 else None


def adopt_orphan_subagents_once(engine: Any) -> int:
    """Once per catalog, bind orphan subagents whose parent now resolves."""

    from zerg.catalogd.schema import SUBAGENT_PARENT_GENERATION
    from zerg.catalogd.schema import catalog_meta

    session_table = StorageSession.__table__
    bound = 0
    with engine.begin() as connection:
        marker = connection.execute(
            select(catalog_meta.c.subagent_parent_generation).where(catalog_meta.c.singleton == 1)
        ).scalar_one_or_none()
        if marker == SUBAGENT_PARENT_GENERATION:
            return 0
        orphans = connection.execute(
            select(
                session_table.c.session_id,
                session_table.c.provider,
                session_table.c.owner_id,
                session_table.c.machine_id,
                session_table.c.subagent_parent_provider_session_id,
                session_table.c.subagent_parent_source_id,
            ).where(
                session_table.c.subagent_parent_session_id.is_(None),
                or_(
                    session_table.c.subagent_parent_provider_session_id.is_not(None),
                    session_table.c.subagent_parent_source_id.is_not(None),
                ),
            )
        ).all()
        now = datetime.now(UTC)
        commit_seq = None
        for child_id, provider, owner_id, machine_id, pointer, source_pointer in orphans:
            parent = (
                _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=str(provider),
                    provider_session_id=str(pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
                if pointer
                else None
            )
            if parent is None and pointer:
                parent = _resolve_session_id_by_source_path(
                    connection,
                    provider=str(provider),
                    source_path=str(pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
            if parent is None and source_pointer:
                parent = _resolve_session_id_by_source_id(
                    connection,
                    provider=str(provider),
                    opaque_source_id=str(source_pointer),
                    owner_id=owner_id,
                    machine_id=str(machine_id),
                )
            if parent is None or parent == str(child_id):
                continue
            if commit_seq is None:
                commit_seq = _advance_commit_seq(connection, now)
            bound += int(
                connection.execute(
                    update(session_table)
                    .where(
                        session_table.c.session_id == str(child_id),
                        session_table.c.subagent_parent_session_id.is_(None),
                    )
                    .values(subagent_parent_session_id=parent, commit_seq=commit_seq, updated_at=now)
                ).rowcount
                or 0
            )
        connection.execute(
            catalog_meta.update().where(catalog_meta.c.singleton == 1).values(subagent_parent_generation=SUBAGENT_PARENT_GENERATION)
        )
    return bound


def release_human_roots_from_worker_flag_once(engine: Any) -> int:
    """Once per catalog, release human-launched roots previously mis-flagged as subagents."""

    from zerg.catalogd.schema import HUMAN_ROOT_WORKER_FLAG_GENERATION
    from zerg.catalogd.schema import catalog_meta
    from zerg.provider_contract.session_visibility_policy import HUMAN_LAUNCH_ACTORS

    session_table = StorageSession.__table__
    catalog = LiveSessionCatalog.__table__
    card = LiveTimelineCard.__table__
    thread = LiveSessionThread.__table__
    projector_table = ProjectorState.__table__
    released = 0
    with engine.begin() as connection:
        marker = connection.execute(
            select(catalog_meta.c.human_root_worker_flag_generation).where(catalog_meta.c.singleton == 1)
        ).scalar_one_or_none()
        if marker == HUMAN_ROOT_WORKER_FLAG_GENERATION:
            return 0
        rows = (
            connection.execute(
                select(session_table).where(
                    session_table.c.is_subagent == 1,
                    session_table.c.launch_actor.in_(sorted(HUMAN_LAUNCH_ACTORS)),
                    session_table.c.subagent_parent_session_id.is_(None),
                    session_table.c.subagent_parent_provider_session_id.is_(None),
                    session_table.c.subagent_parent_source_id.is_(None),
                )
            )
            .mappings()
            .all()
        )
        now = datetime.now(UTC)
        commit_seq = _advance_commit_seq(connection, now) if rows else None
        for row in rows:
            session_id = str(row["session_id"])
            primary_branch_kind = connection.execute(
                select(thread.c.branch_kind).where(thread.c.session_id == session_id, thread.c.is_primary == 1)
            ).scalar_one_or_none()
            hidden = int(
                evaluate_origin_visibility(
                    SessionVisibilityFacts(
                        provider=row["provider"],
                        project=row["project"],
                        environment=row["environment"],
                        origin_kind=row["origin_kind"],
                        launch_actor=row["launch_actor"],
                        launch_surface=row["launch_surface"],
                        cwd=row["cwd"],
                        machine_id=row["machine_id"],
                        primary_thread_is_worker_only=primary_branch_kind == "subagent",
                        is_subagent=False,
                    )
                ).system_hidden
            )
            released += int(
                connection.execute(
                    update(session_table)
                    .where(session_table.c.session_id == session_id, session_table.c.is_subagent == 1)
                    .values(is_subagent=0, hidden_from_default_timeline=hidden, commit_seq=commit_seq, updated_at=now)
                ).rowcount
                or 0
            )
            for policy_table in (catalog, card):
                connection.execute(
                    update(policy_table)
                    .where(policy_table.c.session_id == session_id)
                    .values(hidden_from_default_timeline=hidden, updated_at=now)
                )
            connection.execute(
                update(thread)
                .where(thread.c.session_id == session_id, thread.c.is_primary == 1)
                .values(hidden_from_default_timeline=hidden, updated_at=now)
            )
            connection.execute(
                update(projector_table)
                .where(projector_table.c.session_id == session_id)
                .values(
                    desired_revision=commit_seq,
                    desired_at=now,
                    claimed_revision=None,
                    claim_token=None,
                    worker_id=None,
                    claim_expires_at=None,
                    status="idle",
                    retry_at=None,
                    commit_seq=commit_seq,
                    updated_at=now,
                )
            )
        connection.execute(
            catalog_meta.update()
            .where(catalog_meta.c.singleton == 1)
            .values(human_root_worker_flag_generation=HUMAN_ROOT_WORKER_FLAG_GENERATION)
        )
    return released


def cursor_store_session_id(conversation_id: str) -> str:
    """The session a Cursor ``store.db`` ships under (the engine's ``longhouse_session_id_for_cursor``)."""

    return str(uuid5(NAMESPACE_URL, f"cursor:{conversation_id}"))


def _retire_session_render(connection: Any, session_key: str, observed_at: datetime) -> tuple[int, int, int]:
    sessions = StorageSession.__table__
    render_objects = RenderObject.__table__
    generations = RenderGeneration.__table__
    projector_state = ProjectorState.__table__
    commit_seq = _advance_commit_seq(connection, observed_at)
    retired_render = connection.execute(
        update(render_objects)
        .where(render_objects.c.session_id == session_key, render_objects.c.retired_at.is_(None))
        .values(retired_at=observed_at, retirement_revision=commit_seq)
    ).rowcount
    retired_generations = connection.execute(
        update(generations)
        .where(generations.c.session_id == session_key, generations.c.state != "superseded")
        .values(state="superseded", superseded_at=observed_at, commit_seq=commit_seq, updated_at=observed_at)
    ).rowcount
    connection.execute(
        update(sessions)
        .where(sessions.c.session_id == session_key)
        .values(
            hidden_from_default_timeline=1,
            render_state="retired",
            commit_seq=commit_seq,
            updated_at=observed_at,
        )
    )
    for projector_name in KNOWN_PROJECTORS:
        state = (
            connection.execute(
                select(projector_state).where(
                    projector_state.c.projector == projector_name,
                    projector_state.c.session_id == session_key,
                )
            )
            .mappings()
            .first()
        )
        values = {
            "desired_revision": commit_seq,
            "desired_at": observed_at,
            "claimed_revision": None,
            "claim_token": None,
            "worker_id": None,
            "claim_expires_at": None,
            "status": "idle",
            "failure_count": 0,
            "last_error_code": None,
            "last_error_message": None,
            "retry_at": None,
            "commit_seq": commit_seq,
            "updated_at": observed_at,
        }
        if state is None:
            connection.execute(
                insert(projector_state).values(
                    projector=projector_name,
                    session_id=session_key,
                    completed_revision=0,
                    created_at=observed_at,
                    **values,
                )
            )
        else:
            connection.execute(
                update(projector_state)
                .where(
                    projector_state.c.projector == projector_name,
                    projector_state.c.session_id == session_key,
                )
                .values(**values)
            )
    return commit_seq, int(retired_render or 0), int(retired_generations or 0)


def retire_cursor_transcript_twin(
    connection: Any,
    *,
    session_key: str,
    provider_session_id: str | None,
    observed_at: datetime,
) -> bool:
    """Retire the transcript-file copy of a Cursor conversation whose store copy is its session."""

    conversation = str(provider_session_id or "").strip()
    if not conversation:
        return False
    store_key = cursor_store_session_id(conversation)
    if session_key not in {conversation, store_key}:
        return False
    sessions = StorageSession.__table__
    rows = {
        row["session_id"]: row
        for row in connection.execute(
            select(sessions.c.session_id, sessions.c.provider, sessions.c.owner_id, sessions.c.render_state).where(
                sessions.c.session_id.in_([conversation, store_key])
            )
        ).mappings()
    }
    store, transcript = rows.get(store_key), rows.get(conversation)
    if store is None or transcript is None:
        return False
    if store["provider"] != "cursor" or transcript["provider"] != "cursor" or store["owner_id"] != transcript["owner_id"]:
        return False
    if store["render_state"] != "ready" or transcript["render_state"] == "retired":
        return False
    _retire_session_render(connection, conversation, observed_at)
    return True
