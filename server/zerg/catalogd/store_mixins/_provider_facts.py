"""Provider facts, media refs, and delegation lineage binding helpers."""

from __future__ import annotations

import json
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any

from sqlalchemy import Connection
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy import update
from sqlalchemy.dialects.sqlite import insert as sqlite_insert

from zerg.catalogd.models import MediaObject
from zerg.catalogd.models import SessionMediaRef
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import StorageSession
from zerg.catalogd.store_mixins._common import _delegation_payload
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.catalogd.store_mixins._common import runtime_failure_facts
from zerg.catalogd.store_mixins._console_turns import _input_receipt_dto
from zerg.catalogd.store_mixins._console_turns import _RowReceipt
from zerg.catalogd.store_mixins._storage_render import _NEWEST_SCOPED_SPAWN_FACTS
from zerg.catalogd.store_mixins._storage_render import _normalized_parent_source_id
from zerg.catalogd.store_mixins._storage_render import _resolve_session_id_by_provider_session_id
from zerg.catalogd.store_mixins._storage_render import _resolve_session_id_by_source_path
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionInputAttachment
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.services.background_tasks import TASK_FACT_KINDS
from zerg.services.background_tasks import TASK_NOTICE_READ_LIMIT
from zerg.services.background_tasks import TASK_START_READ_LIMIT
from zerg.services.background_tasks import TURN_PENDING_BACKGROUND
from zerg.services.background_tasks import count_by_kind
from zerg.services.background_tasks import pending_at_turn_ends

# Backoff applied to a "permanent" projection failure, replacing the old
# terminal quarantine. Long enough that a truly unprojectable row is cheap,
# short enough that a fix deployed today heals it today.
PERMANENT_FAILURE_RETRY_INTERVAL = timedelta(hours=1)


def _provider_fact_dto(row: Any) -> dict[str, Any]:
    return {
        "kind": row["kind"],
        "at": (_encode_datetime(row["at"]) if isinstance(row["at"], datetime) else str(row["at"])),
        "source_epoch": row["source_epoch"],
        "source_position": int(row["source_position"]),
        "payload": row["payload_json"],
        "commit_seq": str(row["commit_seq"]),
    }


_DELEGATION_FACT_KINDS = ("delegation.metadata", "delegation.spawn", "delegation.activity")

_SESSION_READ_DELEGATION_FACT_LIMIT = 256

_SESSION_READ_CHECKLIST_FACT_LIMIT = 256

# One row each: the newest recap, goal, provider title, usage, cost, permission
# mode, worktree and waiting summary are what the session chrome shows, and a
# long session's turn facts must never evict them.
_SESSION_READ_LATEST_FACT_KINDS = (
    "session.recap",
    "session.goal",
    "session.title",
    "step.usage",
    "session.cost",
    "session.permission_mode",
    "session.worktree",
    "delegation.waiting",
)

# Per-position turn facts, newest first, so any loaded page can anchor its footers.
_SESSION_READ_TURN_FACT_KINDS = (
    "turn.duration",
    "turn.end",
    # What a turn end left running, sealed beside it when it was written.
    TURN_PENDING_BACKGROUND,
    "step.thinking",
    "message.phase",
    "tool.intent",
    "step.api_error",
    "context.compaction",
    "delegation.task_notification",
    # A background task's start (Antigravity `task-N` handles). It shares the
    # notices' newest-first window, so a start in the read always has its end
    # beside it when that end exists.
    "delegation.background",
)

_SESSION_READ_TURN_FACT_LIMIT = 2_000

_SESSION_READ_SCHEDULED_FACT_LIMIT = 256

# What a catalog detail read carries per session: the newest row of each chrome
# kind and of the two turn-ending kinds, plus bounded schedules and checklists.
_LATEST_PROVIDER_FACT_LIMITS = (
    *((kind, 1) for kind in _SESSION_READ_LATEST_FACT_KINDS),
    ("turn.duration", 1),
    ("turn.end", 1),
    (TURN_PENDING_BACKGROUND, 1),
    # The newest failed step, read against the newest step.usage and turn.end:
    # the session state's provider failure (session_state_facts_projector).
    ("step.api_error", 1),
    ("delegation.scheduled", 32),
    ("session.checklist", 64),
    # Background task starts and ends, so the session state can list the
    # tasks still running when no live registry reports them (Antigravity).
    ("delegation.background", TASK_START_READ_LIMIT),
    ("delegation.task_notification", TASK_NOTICE_READ_LIMIT),
)

# Compact timeline rows still need transcript-backed background task and waiting
# facts for open sessions so the timeline row agrees with the detail view.
_COMPACT_DELEGATION_PROVIDER_FACT_LIMITS = (
    ("delegation.waiting", 1),
    ("turn.duration", 1),
    ("turn.end", 1),
    (TURN_PENDING_BACKGROUND, 1),
    ("step.usage", 1),
    ("step.api_error", 1),
    ("delegation.background", TASK_START_READ_LIMIT),
    ("delegation.task_notification", TASK_NOTICE_READ_LIMIT),
)

# The busiest real session carries a few hundred screenshots; past that the
# session read stops being a bounded payload. The workspace joins what is here
# and simply has no ref for anything beyond it.
_SESSION_READ_MEDIA_REF_LIMIT = 500


def _provider_fact_rows(connection: Connection, *, session_id: str, limit: int = 200) -> list[dict[str, Any]]:
    """Newest provider facts for a session, as the list RPC serves them."""
    table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(table)
            # Capture witnesses are rebuild inputs stored beside the raw, one per
            # envelope; they are not provider facts anyone reads.
            .where(table.c.session_id == session_id, table.c.kind.not_like("capture.%"))
            .order_by(table.c.at.desc(), table.c.source_position.desc(), table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    return [_provider_fact_dto(row) for row in rows]


def _delegation_fact_rows(
    connection: Connection, *, session_id: str, limit: int = _SESSION_READ_DELEGATION_FACT_LIMIT
) -> list[dict[str, Any]]:
    """Bounded, source-ordered raw delegation observations for one session."""
    table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind.in_(_DELEGATION_FACT_KINDS))
            .order_by(table.c.source_position.asc(), table.c.kind.asc(), table.c.id.asc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    return [_provider_fact_dto(row) for row in rows]


def _session_read_provider_facts(connection: Connection, *, session_id: str, page_facts: bool = True) -> list[dict[str, Any]]:
    """The facts the workspace needs, from the coalesced session read.

    ``page_facts=False`` is a header read (no transcript page): it skips the
    per-position turn facts, the bulk of the payload (2,000 rows and 1.2 MB of
    JSON for a long dogfood session), and keeps only the newest turn end and
    duration that ``last_turn`` reads.
    """
    table = SessionProviderFact.__table__
    newest_first = (table.c.at.desc(), table.c.source_position.desc(), table.c.id.desc())
    rows: list[Any] = []
    latest_kinds = (
        _SESSION_READ_LATEST_FACT_KINDS
        if page_facts
        else (*_SESSION_READ_LATEST_FACT_KINDS, "turn.duration", "turn.end", TURN_PENDING_BACKGROUND)
    )
    for kind in latest_kinds:
        rows.extend(
            connection.execute(select(table).where(table.c.session_id == session_id, table.c.kind == kind).order_by(*newest_first).limit(1))
            .mappings()
            .all()
        )
    # Schedules feed the header's crons, so both reads carry the same ones.
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind == "delegation.scheduled")
            .order_by(*newest_first)
            .limit(_SESSION_READ_SCHEDULED_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    if page_facts:
        rows.extend(
            connection.execute(
                select(table)
                .where(table.c.session_id == session_id, table.c.kind.in_(_SESSION_READ_TURN_FACT_KINDS))
                .order_by(*newest_first)
                .limit(_SESSION_READ_TURN_FACT_LIMIT)
            )
            .mappings()
            .all()
        )
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind.in_(_DELEGATION_FACT_KINDS))
            .order_by(table.c.source_position.asc(), table.c.kind.asc(), table.c.id.asc())
            .limit(_SESSION_READ_DELEGATION_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    rows.extend(
        connection.execute(
            select(table)
            .where(table.c.session_id == session_id, table.c.kind == "session.checklist")
            .order_by(*newest_first)
            .limit(_SESSION_READ_CHECKLIST_FACT_LIMIT)
        )
        .mappings()
        .all()
    )
    runtime_meta = connection.execute(
        select(LiveSessionState.__table__.c.runtime_meta_json)
        .where(
            LiveSessionState.__table__.c.session_id == session_id,
            LiveSessionState.__table__.c.runtime_meta_json.is_not(None),
        )
        .limit(1)
    ).scalar()
    return [*(_provider_fact_dto(row) for row in rows), *runtime_failure_facts(runtime_meta)]


_LATEST_PROVIDER_FACTS_SEEK = text(
    "SELECT "
    + ", ".join(column.name for column in SessionProviderFact.__table__.c)
    + " FROM session_provider_facts INDEXED BY ix_session_provider_facts_session_kind_at"
    " WHERE session_id = :session_id AND kind = :kind"
    " ORDER BY at DESC, source_position DESC, id DESC LIMIT :limit"
).columns(*SessionProviderFact.__table__.c)


def _latest_provider_facts_by_session(
    connection: Connection,
    *,
    session_ids: list[str],
    limits: tuple[tuple[str, int], ...] = _LATEST_PROVIDER_FACT_LIMITS,
) -> dict[str, list[dict[str, Any]]]:
    """Newest HUD provider facts per session for catalog reads."""
    if not session_ids:
        return {}
    # One newest-first seek per (session, kind) on ix_session_provider_facts_session_kind_at.
    # A row_number() window over every fact of these kinds ranked the whole
    # history to keep a handful: 21 ms of the 29 ms detail read for a dogfood
    # session with 5,227 step.usage facts, against ~1 ms for the seeks.
    # The index is named, not left to the planner: with some statistics it picks
    # ix_session_provider_facts_kind_at and walks every session's facts of the kind.
    by_session: dict[str, list[dict[str, Any]]] = {}
    for session_id in dict.fromkeys(session_ids):
        for kind, limit in limits:
            for row in connection.execute(
                _LATEST_PROVIDER_FACTS_SEEK,
                {"session_id": session_id, "kind": kind, "limit": limit},
            ).mappings():
                by_session.setdefault(session_id, []).append(_provider_fact_dto(row))
    return by_session


def _input_receipt_rows(connection: Connection, *, session_id: str, limit: int = 50) -> list[dict[str, Any]]:
    """Newest input receipts for a session regardless of status, for provenance."""
    table = LiveSessionInputReceipt.__table__
    turn_table = LiveConsoleTurn.__table__
    rows = (
        connection.execute(
            select(table, turn_table.c.state.label("turn_state"))
            .select_from(table.outerjoin(turn_table, turn_table.c.receipt_id == table.c.id))
            .where(table.c.session_id == session_id)
            .order_by(table.c.created_at.desc(), table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    # Uploaded images per send, in upload order (the order the preview route
    # addresses them by), so a transcript row can show and name them.
    attachment_table = LiveSessionInputAttachment.__table__
    attachments: dict[str, list[dict[str, Any]]] = {}
    if rows:
        for receipt_id, filename, mime_type, byte_size in connection.execute(
            select(
                attachment_table.c.input_receipt_id,
                attachment_table.c.original_filename,
                attachment_table.c.mime_type,
                attachment_table.c.byte_size,
            )
            .where(
                attachment_table.c.session_id == session_id,
                attachment_table.c.input_receipt_id.in_([row["id"] for row in rows]),
                attachment_table.c.expires_at > datetime.now(UTC),
            )
            .order_by(attachment_table.c.created_at.asc(), attachment_table.c.id.asc())
        ):
            attachments.setdefault(str(receipt_id), []).append(
                {"filename": str(filename or "image"), "mime_type": str(mime_type), "byte_size": int(byte_size)}
            )
    # The turn's state tells a client whether a delivered send that never became
    # a transcript row was lost (its run failed before the provider read it).
    return [
        {
            **_input_receipt_dto(_RowReceipt(row)),
            "turn_state": row["turn_state"],
            "attachments": attachments.get(str(row["id"]), []),
        }
        for row in rows
    ]


def _session_read_media_refs(connection: Connection, *, session_id: str) -> list[dict[str, Any]]:
    """Active media references for one session, from the coalesced session read.

    A reference carries the provider source position of the line that mentioned
    the media, and the engine stamps a render record with that same position, so
    the workspace can place each image on the event that owns it. Bytes are never
    in this payload; the client fetches the media blob route.
    """
    refs = SessionMediaRef.__table__
    media = MediaObject.__table__
    # The preview rides the manifest as a hash, and only a preview the store
    # still holds may be offered: an object can be retired independently of the
    # image that points at it. Joining it here keeps that decision with the data
    # rather than trusting whoever wrote the link.
    thumb = media.alias("thumb")
    rows = (
        connection.execute(
            select(
                refs.c.media_hash,
                refs.c.envelope_id,
                refs.c.ref_key,
                media.c.state.label("media_state"),
                media.c.mime_type,
                media.c.byte_size,
                media.c.thumb_hash,
                media.c.width,
                media.c.height,
                thumb.c.state.label("thumb_state"),
                thumb.c.derived_from.label("thumb_derived_from"),
            )
            .select_from(
                refs.outerjoin(media, media.c.media_hash == refs.c.media_hash).outerjoin(thumb, thumb.c.media_hash == media.c.thumb_hash)
            )
            .where(refs.c.session_id == session_id, refs.c.state == "active")
            .order_by(refs.c.id.asc())
            .limit(_SESSION_READ_MEDIA_REF_LIMIT)
        )
        .mappings()
        .all()
    )
    return [_session_media_ref_dto(row) for row in rows]


def _session_media_ref_dto(row) -> dict[str, Any]:
    return {
        "media_hash": str(row["media_hash"]),
        "envelope_id": row["envelope_id"],
        "ref_key": str(row["ref_key"]),
        "media_state": row["media_state"],
        "mime_type": row["mime_type"],
        "byte_size": int(row["byte_size"]) if row["byte_size"] is not None else None,
        "thumb_hash": (row["thumb_hash"] if row["thumb_state"] == "present" and row["thumb_derived_from"] == row["media_hash"] else None),
        "width": row["width"],
        "height": row["height"],
    }


def _insert_provider_facts(
    connection: Connection,
    *,
    session_id: str,
    source_epoch: str,
    provider_facts: tuple[dict[str, Any], ...],
    commit_seq: int,
    now: datetime,
    written: list[dict[str, Any]] | None = None,
) -> int:
    """One immutable row per (session, epoch, position, kind); repeats are no-ops.

    A turn end with no count of its own is sealed here with the background
    work still running at it (``turn.pending_background``), so the record is
    written once, from the whole transcript before it, and never recounted
    from whatever window a later read happens to carry.

    ``written`` receives every row offered, sealed ones included, as the
    session read serves them, when each one was new; it is left empty when
    any row was already stored, because the read then serves the older row.
    """
    if not provider_facts:
        return 0
    table = SessionProviderFact.__table__
    statement = sqlite_insert(table).on_conflict_do_nothing(index_elements=["session_id", "source_epoch", "source_position", "kind"])
    provider_facts = (
        *provider_facts,
        *_sealed_turn_pending_facts(connection, session_id=session_id, source_epoch=source_epoch, provider_facts=provider_facts),
    )
    rows = [
        {
            "session_id": session_id,
            "kind": str(fact["kind"]),
            "at": fact["at"],
            "source_epoch": source_epoch,
            "source_position": int(fact["source_position"]),
            "payload_json": json.dumps(fact["payload"], sort_keys=True, separators=(",", ":")),
            "commit_seq": commit_seq,
            "created_at": now,
        }
        for fact in provider_facts
    ]
    result = connection.execute(statement, rows)
    inserted = int(result.rowcount or 0)
    if written is not None and inserted == len(rows):
        written.extend(
            {
                "kind": row["kind"],
                "at": row["at"].isoformat() if isinstance(row["at"], datetime) else str(row["at"]),
                "source_position": row["source_position"],
                "source_epoch": source_epoch,
                "payload": json.loads(row["payload_json"]),
            }
            for row in rows
        )
    return inserted


_TURN_ENDING_KINDS = ("turn.end", "turn.duration")


def _sealed_turn_pending_facts(
    connection: Connection,
    *,
    session_id: str,
    source_epoch: str,
    provider_facts: tuple[dict[str, Any], ...],
) -> list[dict[str, Any]]:
    """``turn.pending_background`` for the batch's turn ends: the work each left running.

    Folded from the source's task starts and notices before the end. The fold
    starts at the newest seal before the batch's first end, which carries the
    tasks open there, and reads only the task facts stored since; with no seal
    yet it reads the source from the start. A seal is written where work was
    running and where it all stopped, so the newest seal always holds the
    open set, and a source that never ran background work gets none.
    Positions compare only within one epoch, so other epochs are not read. A
    provider's own count (Claude's ``pending_background_agents``) is a
    separate fact the read merges.
    """
    ends: dict[int, Any] = {}
    for fact in provider_facts:
        if fact.get("kind") in _TURN_ENDING_KINDS:
            ends.setdefault(int(fact["source_position"]), fact["at"])
    if not ends:
        return []
    table = SessionProviderFact.__table__
    in_source = (table.c.session_id == session_id, table.c.source_epoch == source_epoch)
    base = connection.execute(
        select(table.c.source_position, table.c.payload_json)
        .where(*in_source, table.c.kind == TURN_PENDING_BACKGROUND, table.c.source_position < min(ends))
        .order_by(table.c.source_position.desc())
        .limit(1)
    ).first()
    base_position = -1
    open_before: dict[str, str] = {}
    if base is not None:
        try:
            sealed_open = json.loads(base.payload_json).get("open")
        except (TypeError, ValueError, AttributeError):
            sealed_open = None
        if isinstance(sealed_open, Mapping):
            base_position = int(base.source_position)
            open_before = {str(task_id): str(kind) for task_id, kind in sealed_open.items()}
    in_range = (*in_source, table.c.source_position >= base_position, table.c.source_position < max(ends))
    batch_tasks = [
        (int(fact["source_position"]), str(fact["kind"]), fact["payload"])
        for fact in provider_facts
        if fact.get("kind") in TASK_FACT_KINDS and isinstance(fact.get("payload"), Mapping)
    ]
    if not open_before and not any(kind == "delegation.background" for _position, kind, _payload in batch_tasks):
        started = connection.execute(select(table.c.id).where(*in_range, table.c.kind == "delegation.background").limit(1)).first()
        if started is None:
            return []
    stored = connection.execute(
        select(table.c.source_position, table.c.kind, table.c.payload_json).where(*in_range, table.c.kind.in_(TASK_FACT_KINDS))
    ).all()
    task_facts: list[tuple[int, str, Mapping[str, Any]]] = []
    for position, kind, payload_json in stored:
        try:
            payload = json.loads(payload_json)
        except (TypeError, ValueError):
            continue
        if isinstance(payload, Mapping):
            task_facts.append((int(position), str(kind), payload))
    task_facts.extend(batch_tasks)
    sealed_facts = []
    previous = open_before
    for position, open_tasks in sorted(pending_at_turn_ends(task_facts, list(ends), open_before=open_before).items()):
        if open_tasks or previous:
            kinds = count_by_kind(open_tasks)
            sealed_facts.append(
                {
                    "kind": TURN_PENDING_BACKGROUND,
                    "at": ends[position],
                    "source_position": position,
                    "payload": {"count": sum(kinds.values()), "kinds": kinds, "open": open_tasks},
                }
            )
        previous = open_tasks
    return sealed_facts


def _delegation_metadata_facts(provider_facts: tuple[dict[str, Any], ...]) -> tuple[dict[str, Any], ...]:
    return tuple(
        payload
        for fact in provider_facts
        if fact.get("kind") == "delegation.metadata"
        and isinstance((payload := _delegation_payload(fact)), dict)
        and isinstance(payload.get("provider_session_id"), str)
    )


def _delegation_native_ids(*, provider_facts: tuple[dict[str, Any], ...], session_facts: Mapping[str, Any]) -> list[str]:
    ids: list[str] = []
    for value in (
        session_facts.get("provider_session_id"),
        *[payload.get("provider_session_id") for payload in _delegation_metadata_facts(provider_facts)],
        # OpenCode records the parent's native session id only in each child
        # metadata entry of the parent's delegation.spawn fact. Preserve that
        # source evidence as a provider alias so a child envelope that arrived
        # first can be adopted when this parent is committed later.
        *[
            child.get("metadata", {}).get("parentSessionId")
            for child in _spawn_child_payloads(provider_facts)
            if isinstance(child.get("metadata"), Mapping)
        ],
    ):
        native_id = str(value or "").strip()
        if native_id and native_id not in ids:
            ids.append(native_id)
    return ids


def _delegation_parent_id(*, provider_facts: tuple[dict[str, Any], ...], session_facts: Mapping[str, Any]) -> str | None:
    explicit = str(session_facts.get("parent_provider_session_id") or "").strip() or None
    candidates = {
        str(payload["parent_provider_session_id"]).strip()
        for payload in _delegation_metadata_facts(provider_facts)
        if payload.get("parent_provider_session_id")
    }
    if explicit is not None:
        return explicit if not candidates or candidates == {explicit} else None
    return next(iter(candidates)) if len(candidates) == 1 else None


def _provider_alias_values_for_session(connection: Connection, *, session_id: str, provider: str) -> list[str]:
    alias = LiveSessionThreadAlias.__table__
    thread = LiveSessionThread.__table__
    values = [
        str(row[0])
        for row in connection.execute(
            select(alias.c.alias_value)
            .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
            .where(
                thread.c.session_id == session_id,
                alias.c.provider == provider,
                alias.c.alias_kind == "provider_session_id",
            )
            .order_by(alias.c.id.asc())
        ).all()
    ]
    native_id = connection.execute(
        select(StorageSession.provider_session_id).where(StorageSession.session_id == session_id, StorageSession.provider == provider)
    ).scalar_one_or_none()
    if native_id and native_id not in values:
        values.append(str(native_id))
    return values


def _spawn_child_payloads(provider_facts: tuple[dict[str, Any], ...]) -> list[dict[str, Any]]:
    children: list[dict[str, Any]] = []
    for fact in provider_facts:
        if fact.get("kind") != "delegation.spawn":
            continue
        payload = _delegation_payload(fact)
        if not isinstance(payload, dict) or not isinstance(payload.get("children"), list):
            continue
        for child in payload["children"]:
            if not isinstance(child, Mapping) or not isinstance(child.get("provider_session_id"), str):
                continue
            children.append(
                {
                    "provider_session_id": str(child["provider_session_id"]),
                    "parent_tool_call_id": child.get("parent_tool_call_id"),
                    "metadata": child.get("metadata") if isinstance(child.get("metadata"), dict) else {},
                }
            )
            if len(children) >= _SESSION_READ_DELEGATION_FACT_LIMIT:
                return children
    return children


def _bind_spawn_child(
    connection: Connection,
    *,
    parent_session_id: str,
    parent_provider: str,
    parent_owner_id: str | None,
    parent_machine_id: str,
    parent_native_ids: list[str],
    child: Mapping[str, Any],
    commit_seq: int,
    commit_time: datetime,
    only_session_id: str | None = None,
) -> int:
    child_native_id = str(child.get("provider_session_id") or "").strip()
    if parent_owner_id is None or child_native_id in parent_native_ids:
        return 0
    storage = StorageSession.__table__
    child_session_ids: set[str] = set()
    if child_native_id:
        resolved_child = _resolve_session_id_by_provider_session_id(
            connection,
            provider=parent_provider,
            provider_session_id=child_native_id,
            owner_id=parent_owner_id,
            machine_id=parent_machine_id,
        )
        if resolved_child is not None:
            child_session_ids.add(resolved_child)
    # Storage-v2 child rows may have no live thread/native alias. Their raw
    # envelope still preserves the exact parent native pointer, so use that
    # indexed lineage column as the late-arrival key in this scope.
    if not child_session_ids and parent_native_ids:
        pointer_rows = connection.execute(
            select(storage.c.session_id).where(
                storage.c.provider == parent_provider,
                storage.c.owner_id == str(parent_owner_id),
                storage.c.machine_id == parent_machine_id,
                storage.c.is_subagent == 1,
                storage.c.subagent_parent_provider_session_id.in_(parent_native_ids),
                # A retired duplicate child is not a candidate either; counting
                # it left the live worker unresolved (same defect as parents).
                storage.c.raw_state != "retired",
                storage.c.render_state != "retired",
            )
        ).all()
        # A native-less row must already identify itself as a worker. A plain
        # fork's parent pointer is ancestry, not evidence it is the spawned
        # worker. Multiple workers sharing the pointer remain unresolved.
        if len(pointer_rows) == 1:
            child_session_ids.add(str(pointer_rows[0][0]))
    child_session_ids.discard(parent_session_id)
    if only_session_id is not None:
        child_session_ids &= {only_session_id}
    if not child_session_ids:
        return 0
    parent_native_id = parent_native_ids[0] if parent_native_ids else None
    parent_tool_call_id = str(child.get("parent_tool_call_id") or "").strip() or None
    bound = 0
    for child_session_id in child_session_ids:
        child_row = connection.execute(select(storage).where(storage.c.session_id == child_session_id)).mappings().first()
        if child_row is None:
            continue
        existing_parent_native = str(child_row["subagent_parent_provider_session_id"] or "").strip() or None
        existing_parent_session = str(child_row["subagent_parent_session_id"] or "").strip() or None
        if existing_parent_native not in (None, parent_native_id) or existing_parent_session not in (None, parent_session_id):
            continue
        hidden = int(evaluate_origin_visibility(SessionVisibilityFacts(is_subagent=True)).system_hidden)
        values: dict[str, Any] = {
            "subagent_parent_session_id": parent_session_id,
            "is_subagent": 1,
            "hidden_from_default_timeline": hidden,
            "updated_at": commit_time,
            "commit_seq": commit_seq,
        }
        if parent_native_id is not None:
            values["subagent_parent_provider_session_id"] = parent_native_id
        if parent_tool_call_id is not None and child_row["subagent_parent_tool_call_id"] is None:
            values["subagent_parent_tool_call_id"] = parent_tool_call_id
        bound += int(connection.execute(update(storage).where(storage.c.session_id == child_session_id).values(**values)).rowcount or 0)
        for policy_table in (LiveSessionCatalog.__table__, LiveTimelineCard.__table__):
            connection.execute(
                update(policy_table)
                .where(policy_table.c.session_id == child_session_id)
                .values(hidden_from_default_timeline=hidden, updated_at=commit_time)
            )
        thread = LiveSessionThread.__table__
        connection.execute(
            update(thread)
            .where(thread.c.session_id == child_session_id, thread.c.is_primary == 1)
            .values(hidden_from_default_timeline=hidden, updated_at=commit_time)
        )
    return bound


def _apply_delegation_lineage(
    connection: Connection,
    *,
    session_id: str,
    provider: str,
    owner_id: str | None,
    machine_id: str,
    native_ids: list[str],
    provider_facts: tuple[dict[str, Any], ...],
    session_facts: Mapping[str, Any] | None = None,
    commit_seq: int,
    commit_time: datetime,
) -> int:
    """Bind only owner/machine/provider-matching source observations.

    Spawn rows stay immutable provider facts. Resolved children receive native
    parent/tool lineage; an exact spawn also authorizes worker-only visibility.
    This never creates a child or infers a live pending claim from ancestry.
    """

    if owner_id is None:
        return 0
    bound = 0
    current_facts = session_facts or {}
    parent_native_id = _delegation_parent_id(provider_facts=provider_facts, session_facts=current_facts)
    parent_source_id = _normalized_parent_source_id(parent_native_id or "")
    if parent_native_id and parent_native_id not in native_ids:
        # Resolve native ids and OMP absolute parentSession paths through the
        # same scoped source identity used by commit_raw_object. Never replace
        # the raw pointer with an alias: later envelopes and audit evidence
        # must retain exactly what the provider supplied.
        parent_session_id = _resolve_session_id_by_provider_session_id(
            connection,
            provider=provider,
            provider_session_id=parent_native_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if parent_session_id is None:
            parent_session_id = _resolve_session_id_by_source_path(
                connection,
                provider=provider,
                source_path=parent_native_id,
                owner_id=owner_id,
                machine_id=machine_id,
            )
        current = (
            connection.execute(select(StorageSession.__table__).where(StorageSession.__table__.c.session_id == session_id))
            .mappings()
            .first()
        )
        current_parent_native = str((current or {}).get("subagent_parent_provider_session_id") or "").strip() or None
        current_parent_source = str((current or {}).get("subagent_parent_source_id") or "").strip() or None
        current_parent_session = str((current or {}).get("subagent_parent_session_id") or "").strip() or None
        if (
            parent_session_id is not None
            and parent_session_id != session_id
            and current_parent_native in (None, parent_native_id)
            and current_parent_source in (None, parent_source_id)
            and current_parent_session in (None, parent_session_id)
        ):
            values: dict[str, Any] = {
                "subagent_parent_provider_session_id": parent_native_id,
                "subagent_parent_session_id": parent_session_id,
                "updated_at": commit_time,
                "commit_seq": commit_seq,
            }
            if parent_source_id is not None:
                values["subagent_parent_source_id"] = parent_source_id
            bound += int(
                connection.execute(
                    update(StorageSession.__table__).where(StorageSession.__table__.c.session_id == session_id).values(**values)
                ).rowcount
                or 0
            )
    for child in _spawn_child_payloads(provider_facts):
        bound += _bind_spawn_child(
            connection,
            parent_session_id=session_id,
            parent_provider=provider,
            parent_owner_id=owner_id,
            parent_machine_id=machine_id,
            parent_native_ids=native_ids,
            child=child,
            commit_seq=commit_seq,
            commit_time=commit_time,
        )

    # A parent spawn can arrive before the child has an envelope. On the
    # child's later commit, inspect only a bounded owner-scoped slice of spawn
    # facts; no global source-head scan or graph is needed. A raw child may
    # have no native alias, but its exact parent pointer is still indexed.
    #
    # This scan can only ever bind the committing session: every other child
    # binds on its own commit or on its parent's (the loop above). Binding
    # others here made every commit re-resolve every child of the newest 256
    # spawn facts on the machine; with Claude subagents (no native child id)
    # that cost 0.3-2 s of writer time per commit on the dogfood catalog and
    # timed out interactive writes queued behind it.
    current = (
        connection.execute(
            select(
                StorageSession.__table__.c.subagent_parent_provider_session_id,
                StorageSession.__table__.c.subagent_parent_session_id,
            ).where(StorageSession.__table__.c.session_id == session_id)
        )
        .mappings()
        .first()
    )
    current_parent_pointer = str((current or {}).get("subagent_parent_provider_session_id") or "").strip()
    if not native_ids and not current_parent_pointer:
        return bound
    # A child keeps the first parent it is bound to (`_bind_spawn_child` refuses
    # a different one), so only that parent's spawn facts can still matter. An
    # unbound child with a pointer can only be claimed by the parent the
    # pointer resolves to, when it resolves.
    expected_parent = str((current or {}).get("subagent_parent_session_id") or "").strip() or None
    if expected_parent is None and current_parent_pointer:
        expected_parent = _resolve_session_id_by_provider_session_id(
            connection,
            provider=provider,
            provider_session_id=current_parent_pointer,
            owner_id=owner_id,
            machine_id=machine_id,
        )
    rows = (
        connection.execute(
            _NEWEST_SCOPED_SPAWN_FACTS,
            {
                "session_id": session_id,
                "owner_id": str(owner_id),
                "machine_id": machine_id,
                "provider": provider,
                "limit": _SESSION_READ_DELEGATION_FACT_LIMIT,
            },
        )
        .mappings()
        .all()
    )
    for row in rows:
        if expected_parent is not None and str(row["session_id"]) != expected_parent:
            continue
        try:
            payload = json.loads(str(row["payload_json"]))
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if not isinstance(payload, dict) or not isinstance(payload.get("children"), list):
            continue
        for child in payload["children"]:
            child_native_id = str(child.get("provider_session_id") or "").strip() if isinstance(child, Mapping) else ""
            if not child_native_id and not current_parent_pointer:
                # A native-less child resolves only through its parent pointer;
                # this session has none, so it cannot be that child.
                continue
            if isinstance(child, Mapping) and (not native_ids or not child_native_id or child_native_id in native_ids):
                child_metadata = child.get("metadata") if isinstance(child.get("metadata"), Mapping) else {}
                parent_pointer = str(child_metadata.get("parentSessionId") or "").strip()
                if parent_pointer and _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=provider,
                    provider_session_id=parent_pointer,
                    owner_id=owner_id,
                    machine_id=machine_id,
                ) != str(row["session_id"]):
                    # Multiple scoped spawn facts for one native parent pointer
                    # are ambiguous; leave the child unresolved rather than
                    # selecting whichever fact happens to be newest.
                    continue
                parent_native_ids = _provider_alias_values_for_session(
                    connection,
                    session_id=str(row["session_id"]),
                    provider=provider,
                )
                parent_native_ids.extend(
                    value
                    for value in _delegation_native_ids(
                        provider_facts=(
                            {
                                "kind": "delegation.spawn",
                                "payload": payload,
                            },
                        ),
                        session_facts={},
                    )
                    if value not in parent_native_ids
                )
                bound += _bind_spawn_child(
                    connection,
                    parent_session_id=str(row["session_id"]),
                    parent_provider=provider,
                    parent_owner_id=owner_id,
                    parent_machine_id=machine_id,
                    parent_native_ids=parent_native_ids,
                    child=child,
                    commit_seq=commit_seq,
                    commit_time=commit_time,
                    only_session_id=session_id,
                )
    return bound
