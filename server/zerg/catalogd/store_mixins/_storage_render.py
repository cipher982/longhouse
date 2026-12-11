"""Storage v2 render projections, title eligibility clauses, identity resolution, and projector repair SQL."""

from __future__ import annotations

import hashlib
import json
import os
from collections.abc import Iterable
from collections.abc import Mapping
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from typing import Any

from sqlalchemy import DateTime
from sqlalchemy import and_
from sqlalchemy import bindparam
from sqlalchemy import column
from sqlalchemy import delete
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import text
from sqlalchemy import update

from zerg.catalogd.models import ProjectorState
from zerg.catalogd.models import RawObject as LiveRawObject
from zerg.catalogd.models import RenderGeneration
from zerg.catalogd.models import RenderObject
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import _current_commit_seq
from zerg.catalogd.store_mixins._common import KNOWN_PROJECTORS
from zerg.catalogd.store_mixins._common import SEMANTIC_PROJECTOR_ID
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID
from zerg.models.live_store import LiveAPNSLiveActivityRegistration
from zerg.models.live_store import LiveControlLease
from zerg.models.live_store import LiveInteractionRequest
from zerg.models.live_store import LiveLaunchReadiness
from zerg.models.live_store import LiveMachineControlOperation
from zerg.models.live_store import LiveNotificationClientPresence
from zerg.models.live_store import LiveRuntimeState
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionInputAttachment
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionLivePreview
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.provider_contract.internal_sessions import SYNTHETIC_BENCH_PROJECTS
from zerg.provider_contract.session_title import RESUME_SEED_TOKEN
from zerg.provider_contract.session_title import sanitize_timeline_title
from zerg.provider_contract.session_title import sanitize_title
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.provider_contract.session_visibility_policy import title_origin_eligible_clause
from zerg.storage_v2.contracts import DurableReceipt
from zerg.storage_v2.turn_state import decode_turn_json
from zerg.storage_v2.turn_state import encode_turn_json
from zerg.storage_v2.turn_state import fold_turn_tails

# Storage-v2 per-row title retry budget. Shared provider failures (auth,
# timeout, rate limit, or service outage) belong to the
# dependency circuit and do not spend this budget. The cap remains for
# row-specific malformed input or programming errors so one pathological
# session cannot retry forever.
MAX_TITLE_ATTEMPTS = 5

RETRYABLE_TITLE_ROW_ERRORS = frozenset({"empty_model_response"})

TITLE_ROW_TRANSIENT_RETRY_DELAY = timedelta(minutes=5)

TITLE_DEPENDENCY_USE_CASE = "session_title"

TITLE_DEPENDENCY_PROBE_DELAY = timedelta(seconds=60)

TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY = timedelta(seconds=5)

TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION = 2

TITLE_BACKLOG_DEGRADED_AFTER = timedelta(minutes=5)


def _title_auth_failure_clause(table):
    """Match only legacy title errors that identify shared credential failure."""

    error = func.lower(func.coalesce(table.c.title_last_error, ""))
    return or_(
        error.like("%401%"),
        error.like("%403%"),
        error.like("%unauthoriz%"),
        error.like("%forbidden%"),
        error.like("%authentication%"),
        error.like("%api key%"),
        error.like("%user not found%"),
    )


def _title_availability_failure_clause(table):
    """Match legacy shared-provider failures written before the circuit grew."""

    error = func.lower(func.coalesce(table.c.title_last_error, ""))
    return or_(
        error.like("%timeout%"),
        error.like("%timed out%"),
        error.like("%rate limit%"),
        error.like("%429%"),
        error.like("%500%"),
        error.like("%502%"),
        error.like("%503%"),
        error.like("%504%"),
        error.like("%temporarily unavailable%"),
        error.like("%connection%"),
    )


def _legacy_title_dependency_failure_clause(table):
    """Terminal debt attributable to a pre-circuit shared provider failure."""

    return and_(
        table.c.title_attempt_count >= MAX_TITLE_ATTEMPTS,
        or_(_title_auth_failure_clause(table), _title_availability_failure_clause(table)),
    )


def _retryable_title_row_failure_clause(table):
    """Row-local model output failures that remain durable obligations."""

    return func.lower(func.coalesce(table.c.title_last_error, "")).in_(RETRYABLE_TITLE_ROW_ERRORS)


def _title_anchor_replaceable_clause(table):
    """Anchors a Longhouse AI title may still write over.

    Empty, a provider-native fallback, or a leaked provider special token
    (`<｜DSML｜tool_calls>`) stored before the title sanitizer rejected them.
    Selection, the dependency claim, and completion must agree on this set, or
    the reconciler re-selects rows the claim then refuses, forever.
    """

    return or_(
        table.c.anchor_title.is_(None),
        table.c.anchor_title == "",
        table.c.anchor_title_source == "provider",
        table.c.anchor_title.like("<｜%"),
        table.c.anchor_title.like("<|%"),
    )


def _title_anchor_replaceable(anchor_title: object, anchor_title_source: object) -> bool:
    anchor = str(anchor_title or "")
    return not anchor or anchor_title_source == "provider" or anchor.startswith(("<｜", "<|"))


def _storage_title_obligation_clause(table):
    """Rows that should eventually receive an AI title."""

    worker_only = (
        select(LiveSessionThread.__table__.c.id)
        .where(
            LiveSessionThread.__table__.c.session_id == table.c.session_id,
            LiveSessionThread.__table__.c.is_primary == 1,
            LiveSessionThread.__table__.c.branch_kind.in_(("subagent", "continuation")),
        )
        .exists()
    )
    return and_(
        table.c.user_messages > 0,
        or_(table.c.provider != "claude", table.c.semantic_projection_version >= 1),
        # A provider-native name is only a fallback: it never blocks the
        # Longhouse AI title, the single title authority. An unanchored row
        # and a provider-sourced anchor both remain obligations; only an
        # anchor the AI itself wrote (or a legacy anchor with no recorded
        # source, already served as "ai") is done.
        _title_anchor_replaceable_clause(table),
        table.c.first_user_message_preview.is_not(None),
        func.length(func.trim(table.c.first_user_message_preview)) > 0,
        ~table.c.first_user_message_preview.contains(RESUME_SEED_TOKEN, autoescape=True),
        ~func.lower(func.coalesce(table.c.project, "")).in_(SYNTHETIC_BENCH_PROJECTS),
        or_(table.c.title_last_error.is_(None), table.c.title_last_error != "no_meaningful_user_text"),
        title_origin_eligible_clause(table),
        ~worker_only,
    )


def _storage_title_candidate_clause(table, *, observed_at: datetime):
    """Due executable subset of the durable title obligation set."""

    return and_(
        _storage_title_obligation_clause(table),
        or_(table.c.title_retry_at.is_(None), table.c.title_retry_at <= observed_at),
        or_(
            table.c.title_attempt_count < MAX_TITLE_ATTEMPTS,
            table.c.title_dependency_incident_id.is_not(None),
            _retryable_title_row_failure_clause(table),
        ),
    )


def _source_epoch_dto(row) -> dict[str, Any]:
    return {
        "source_epoch": str(row["source_epoch"]),
        "tenant_id": str(row["tenant_id"]),
        "machine_id": str(row["machine_id"]),
        "provider": str(row["provider"]),
        "opaque_source_id": str(row["opaque_source_id"]),
        "range_kind": str(row["range_kind"]),
        "state": str(row["state"]),
        "predecessor_source_epoch": row["predecessor_source_epoch"],
        "replaced_by_source_epoch": row["replaced_by_source_epoch"],
        "accepted_through": str(int(row["accepted_through"])),
        "object_count": int(row["object_count"]),
        "commit_seq": str(row["commit_seq"]),
        "closed_commit_seq": str(row["closed_commit_seq"]) if row["closed_commit_seq"] is not None else None,
        "opened_at": _encode_datetime(row["opened_at"]),
        "closed_at": _encode_datetime(row["closed_at"]),
        "close_reason": row["close_reason"],
    }


def _raw_object_receipt(row) -> dict[str, object]:
    missing = tuple(json.loads(str(row["missing_media_hashes_json"] or "[]")))
    return DurableReceipt(
        envelope_id=str(row["envelope_id"]),
        object_hash=str(row["object_hash"]),
        commit_seq=int(row["commit_seq"]),
        render_state=str(row["render_state"]),
        media_state=str(row["media_state"]),
        missing_media_hashes=missing,
    ).as_wire()


def _raw_object_manifest_dto(row) -> dict[str, Any]:
    return {
        "envelope_id": str(row["envelope_id"]),
        "tenant_id": str(row["tenant_id"]),
        "session_id": str(row["session_id"]),
        "machine_id": str(row["machine_id"]),
        "provider": str(row["provider"]),
        "opaque_source_id": str(row["opaque_source_id"]),
        "source_epoch": str(row["source_epoch"]),
        "range_kind": str(row["range_kind"]),
        "range_start": str(int(row["range_start"])),
        "range_end": str(int(row["range_end"])),
        "record_count": int(row["record_count"]),
        "object_hash": str(row["object_hash"]),
        "payload_hash": str(row["payload_hash"]),
        "object_path": str(row["object_path"]),
        "uncompressed_size": int(row["uncompressed_size"]),
        "compressed_size": int(row["compressed_size"]),
        "provenance_kind": str(row["provenance_kind"]),
        "commit_seq": str(row["commit_seq"]),
        "render_state": str(row["render_state"]),
        "media_state": str(row["media_state"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "retirement_revision": (str(row["retirement_revision"]) if row["retirement_revision"] is not None else None),
    }


def _session_keeps_published_render(connection, session: Mapping[str, Any] | None) -> bool:
    """Whether a session that publishes a render still does, after a render-less commit.

    ``sessions.render_state`` is a session-level fact: ``ready`` means the
    session serves a current render generation, and only a commit that carries
    a manifest (or a repair that restores a generation) publishes one.
    A raw-only commit -- Cursor's ``agent-transcripts`` projection, which must
    never claim render authority over ``store.db`` -- attaches no render and
    withdraws none, so it leaves ``ready`` alone. The exception is a
    replacement epoch that retires the last live render object of the current
    generation in the same transaction: nothing is then published, and
    ``pending`` is the truth.
    """

    if session is None or session["render_state"] != "ready" or session["current_render_generation"] is None:
        return False
    objects = RenderObject.__table__
    generations = RenderGeneration.__table__
    return (
        connection.execute(
            select(objects.c.object_id)
            .select_from(objects.join(generations, generations.c.generation_id == objects.c.generation_id))
            .where(
                objects.c.generation_id == session["current_render_generation"],
                generations.c.state == "current",
                objects.c.retired_at.is_(None),
            )
            .limit(1)
        ).first()
        is not None
    )


def _generation_covers(connection, *, session_id: str, candidate: str, current: str) -> bool:
    """Whether `candidate` holds an object for every live native envelope `current` serves.

    A host generation becomes current only when it covers what is served now,
    so a generation that a revision bump started serves nothing partial.
    Legacy-imported envelopes do not count: a session that has native raw
    serves the native re-ship, which replaces the legacy import.
    """
    objects = RenderObject.__table__
    raw = LiveRawObject.__table__
    held = objects.alias("held")
    missing = connection.execute(
        select(objects.c.source_envelope_id)
        .where(
            objects.c.session_id == session_id,
            objects.c.generation_id == current,
            objects.c.retired_at.is_(None),
            objects.c.source_envelope_id.in_(
                select(raw.c.envelope_id).where(
                    raw.c.session_id == session_id, raw.c.retired_at.is_(None), raw.c.provenance_kind == "native"
                )
            ),
            ~select(held.c.object_id)
            .where(
                held.c.generation_id == candidate,
                held.c.source_envelope_id == objects.c.source_envelope_id,
                held.c.retired_at.is_(None),
            )
            .exists(),
        )
        .limit(1)
    ).first()
    return missing is None


def _promote_generation_if_covering(
    connection,
    *,
    session_id: str,
    candidate: str,
    commit_seq: int,
    commit_time: datetime,
) -> bool:
    """Make `candidate` the session's current generation if it covers the current one."""
    generation = RenderGeneration.__table__
    sessions = StorageSession.__table__
    current = connection.execute(select(sessions.c.current_render_generation).where(sessions.c.session_id == session_id)).scalar()
    if current is not None and str(current) == candidate:
        return True
    if current is not None and not _generation_covers(connection, session_id=session_id, candidate=candidate, current=str(current)):
        return False
    connection.execute(
        update(generation)
        .where(generation.c.session_id == session_id, generation.c.generation_id != candidate, generation.c.state == "current")
        .values(state="superseded", superseded_at=commit_time, commit_seq=commit_seq, updated_at=commit_time)
    )
    _recompute_render_generation_projection(
        connection, session_id=session_id, generation_id=candidate, commit_seq=commit_seq, commit_time=commit_time
    )
    connection.execute(update(sessions).where(sessions.c.session_id == session_id).values(render_state="ready"))
    return True


def _advance_transcript_revision(connection, *, session_ids: Iterable[str], commit_seq: int) -> None:
    """Record that what these sessions' transcript rows show changed at `commit_seq`.

    `storage_sessions.transcript_revision` is the one coordinate a client
    compares to decide whether the rows it holds are older than the server's
    (control-plane spec transcript-revision-sync.md). Every write that changes
    a served row or its decoration (render objects, provider facts, input
    links, media) calls this in the same transaction, so a read only ever sees
    it rise. Runtime, title and read-state writes never do: they would make
    every open page re-read its transcript.
    """
    ids = sorted({str(session_id) for session_id in session_ids})
    if not ids:
        return
    sessions = StorageSession.__table__
    connection.execute(
        update(sessions)
        .where(sessions.c.session_id.in_(ids), sessions.c.transcript_revision < commit_seq)
        .values(transcript_revision=commit_seq)
    )


def _fold_generation_turn_state(rows: Iterable[Any]) -> dict[str, Any]:
    """Fold every object's turn tail in transcript order (storage_v2.turn_state).

    ``through`` records the last folded order key, so an ingest commit can tell
    an object that lands before what it already folded and refold instead.
    """

    ordered = sorted(
        (row for row in rows if int(row["event_count"]) > 0 and row["first_order_key"] is not None),
        key=lambda row: tuple(json.loads(str(row["first_order_key"]))),
    )
    state = fold_turn_tails(decode_turn_json(row["turn_tail"]) for row in ordered)
    through = None
    for row in ordered:
        if row["last_order_key"] is not None:
            through = _maximum_order_key(through, row["last_order_key"])
    state["through"] = through
    return state


def _recompute_render_generation_projection(
    connection,
    *,
    session_id: str,
    generation_id: str,
    commit_seq: int,
    commit_time: datetime,
    reset_derived_title: bool = False,
    semantic_projection_version: int | None = None,
    rows_changed: bool = True,
) -> None:
    """Rebuild bounded heads after the rare source-epoch replacement path.

    `rows_changed=False` (a semantic repair that only marked objects settled
    or corrected their aggregates) rebuilds the heads without raising
    transcript_revision: nothing a transcript read serves changed.
    """

    generation = RenderGeneration.__table__
    objects = RenderObject.__table__
    sessions = StorageSession.__table__
    rows = list(
        connection.execute(
            select(objects).where(
                objects.c.session_id == session_id,
                objects.c.generation_id == generation_id,
                objects.c.retired_at.is_(None),
            )
        )
        .mappings()
        .all()
    )
    first_order = None
    last_order = None
    first_preview_row = None
    last_preview_row = None
    for row in rows:
        first_order = _minimum_order_key(first_order, row["first_order_key"])
        last_order = _maximum_order_key(last_order, row["last_order_key"])
        if (
            row["first_user_message_preview"] is not None
            and row["first_order_key"] is not None
            and (
                first_preview_row is None
                or tuple(json.loads(str(row["first_order_key"]))) < tuple(json.loads(str(first_preview_row["first_order_key"])))
            )
        ):
            first_preview_row = row
        if (
            row["last_visible_text_preview"] is not None
            and row["last_order_key"] is not None
            and (
                last_preview_row is None
                or tuple(json.loads(str(row["last_order_key"]))) > tuple(json.loads(str(last_preview_row["last_order_key"])))
            )
        ):
            last_preview_row = row
    source_ids = sorted(str(row["source_envelope_id"]) for row in rows)
    source_chain_hash = hashlib.sha256(
        b"longhouse-render-source-set-v1\0" + b"".join(bytes.fromhex(value) for value in source_ids)
    ).hexdigest()
    generation_values = {
        "state": "current",
        "source_chain_hash": source_chain_hash,
        "object_count": len(rows),
        "event_count": sum(int(row["event_count"]) for row in rows),
        "first_order_key": first_order,
        "last_order_key": last_order,
        "commit_seq": commit_seq,
        "updated_at": commit_time,
    }
    connection.execute(update(generation).where(generation.c.generation_id == generation_id).values(**generation_values))
    if rows_changed:
        _advance_transcript_revision(connection, session_ids=(session_id,), commit_seq=commit_seq)
    session_row = connection.execute(select(sessions).where(sessions.c.session_id == session_id)).mappings().first()
    projection_values: dict[str, Any] = {
        "current_render_generation": generation_id,
        "user_messages": sum(int(row["user_messages"]) for row in rows),
        "assistant_messages": sum(int(row["assistant_messages"]) for row in rows),
        "tool_calls": sum(int(row["tool_calls"]) for row in rows),
        "semantic_projection_version": (
            semantic_projection_version
            if semantic_projection_version is not None
            else min((int(row["semantic_projection_version"] or 0) for row in rows), default=0)
        ),
        "summary_title": func.coalesce(
            sessions.c.summary_title,
            sanitize_timeline_title(
                str(first_preview_row["first_user_message_preview"]) if first_preview_row is not None else None,
                max_words=6,
            ),
        ),
        "first_user_message_preview": (str(first_preview_row["first_user_message_preview"]) if first_preview_row is not None else None),
        # From the same object as the preview, so title input and preview agree.
        "title_source_text": (first_preview_row["first_user_message_title_source"] if first_preview_row is not None else None),
        "last_visible_text_preview": (str(last_preview_row["last_visible_text_preview"]) if last_preview_row is not None else None),
        "turn_state": encode_turn_json(_fold_generation_turn_state(rows)),
    }
    reset_title = bool(
        reset_derived_title
        and session_row is not None
        and _semantic_title_needs_reset(
            old_first_preview=session_row["first_user_message_preview"],
            old_summary_title=session_row["summary_title"],
            old_anchor_title=session_row["anchor_title"],
            new_first_preview=projection_values["first_user_message_preview"],
        )
    )
    if reset_title:
        # A pre-semantic title may have been generated from a provider-local
        # command. Clear both the drifting summary and its frozen headline so
        # the normal title reconciler can regenerate from the recovered first
        # conversational prompt. There is no user-editable title field here;
        # anchor_title is the write-once AI projection.
        projection_values.update(
            {
                "summary_title": sanitize_timeline_title(
                    str(projection_values["first_user_message_preview"] or ""),
                    max_words=6,
                ),
                "anchor_title": None,
                "title_retry_at": commit_time,
                "title_last_error": None,
            }
        )
    connection.execute(update(sessions).where(sessions.c.session_id == session_id).values(**projection_values))
    if reset_title:
        connection.execute(
            update(LiveSessionCatalog.__table__)
            .where(LiveSessionCatalog.__table__.c.session_id == session_id)
            .values(
                summary_title=None,
                anchor_title=None,
                title_retry_at=commit_time,
                title_last_error=None,
                first_user_message_preview=projection_values["first_user_message_preview"],
                last_visible_text_preview=projection_values["last_visible_text_preview"],
                user_messages=projection_values["user_messages"],
                assistant_messages=projection_values["assistant_messages"],
                tool_calls=projection_values["tool_calls"],
                updated_at=commit_time,
            )
        )
        connection.execute(
            update(LiveTimelineCard.__table__)
            .where(LiveTimelineCard.__table__.c.session_id == session_id)
            .values(
                summary_title=None,
                first_user_message_preview=projection_values["first_user_message_preview"],
                last_visible_text_preview=projection_values["last_visible_text_preview"],
                user_messages=projection_values["user_messages"],
                assistant_messages=projection_values["assistant_messages"],
                tool_calls=projection_values["tool_calls"],
                updated_at=commit_time,
            )
        )


def _semantic_title_needs_reset(
    *,
    old_first_preview: object,
    old_summary_title: object,
    old_anchor_title: object,
    new_first_preview: object,
) -> bool:
    """Reset titles when semantic repair removes the entire first-message set.

    Storage-v2 version-zero is also used for unrelated legacy rows. When a
    repaired projection still has a conversational first message, preserve a
    frozen title unless it plainly equals the old fallback or contains native
    control markup. When the repaired projection has no first message at all,
    the old title cannot be justified by semantic content; this also handles
    an LLM title that paraphrased a provider-local control.
    """

    old_first = str(old_first_preview or "").strip()
    new_first = str(new_first_preview or "").strip()
    if not old_first or old_first == new_first:
        return False
    old_fallback = sanitize_title(old_first, max_words=6)
    lowered = old_first.lower()
    old_first_was_control = any(
        marker in lowered
        for marker in (
            "<local-command-caveat>",
            "<local-command-stdout>",
            "<command-name>",
            "<command-message>",
            "<command-args>",
        )
    )
    if not new_first:
        # A control-only session has no replacement preview. The old AI title
        # may be a paraphrase, so comparing strings cannot establish that it
        # is safe to keep. This path only runs while converting a version-zero
        # projection whose complete aggregate now has no semantic prompt.
        return bool(str(old_summary_title or "").strip() or str(old_anchor_title or "").strip())
    if old_fallback and str(old_summary_title or "").strip() == old_fallback:
        return True
    if old_fallback and str(old_anchor_title or "").strip() == old_fallback:
        return True
    return old_first_was_control


def _minimum_order_key(left: object, right: object) -> str | None:
    values = [value for value in (left, right) if value is not None]
    return min(values, key=lambda value: tuple(json.loads(str(value)))) if values else None


def _maximum_order_key(left: object, right: object) -> str | None:
    values = [value for value in (left, right) if value is not None]
    return max(values, key=lambda value: tuple(json.loads(str(value)))) if values else None


def _render_order_columns(first: object, last: object) -> dict[str, object | None]:
    values: dict[str, object | None] = {}
    fields = (
        "order_time_us",
        "machine_id",
        "provider",
        "opaque_source_id",
        "source_epoch",
        "source_position",
        "event_subordinal",
    )
    for prefix, raw in (("first", first), ("last", last)):
        decoded = json.loads(str(raw)) if raw is not None else [None] * len(fields)
        values.update({f"{prefix}_{field}": value for field, value in zip(fields, decoded, strict=True)})
    return values


def _runtime_dependency_dto(row) -> dict[str, Any]:
    return {
        "use_case": str(row["use_case"]),
        "provider": str(row["provider"]),
        "model": str(row["model"]),
        "credential_binding": str(row["credential_binding"]),
        "state": str(row["state"]),
        "incident_id": row["incident_id"],
        "failure_class": row["failure_class"],
        "first_failure_at": _encode_datetime(row["first_failure_at"]),
        "last_failure_at": _encode_datetime(row["last_failure_at"]),
        "next_probe_at": _encode_datetime(row["next_probe_at"]),
        # This is a one-way fingerprint used only to notice credential repair;
        # it is not credential material and cannot be reversed into the key.
        "credential_generation": str(row["credential_generation"]),
        "probe_expires_at": _encode_datetime(row["probe_expires_at"]),
        "last_error": row["last_error"],
        "recovered_at": _encode_datetime(row["recovered_at"]),
        "legacy_repair_version": int(row["legacy_repair_version"] or 0),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _storage_session_dto(row) -> dict[str, Any]:
    return {
        "session_id": str(row["session_id"]),
        "tenant_id": str(row["tenant_id"]),
        "owner_id": row["owner_id"],
        "provider": str(row["provider"]),
        "environment": str(row["environment"]),
        "machine_id": str(row["machine_id"]),
        "project": row["project"],
        "cwd": row["cwd"],
        "git_repo": row["git_repo"],
        "git_branch": row["git_branch"],
        "started_at": _encode_datetime(row["started_at"]),
        "last_activity_at": _encode_datetime(row["last_activity_at"]),
        "ended_at": _encode_datetime(row["ended_at"]),
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "summary_title": row["summary_title"],
        "anchor_title": row["anchor_title"],
        "anchor_title_source": row["anchor_title_source"],
        "title_attempt_count": int(row["title_attempt_count"] or 0),
        "title_last_attempt_at": _encode_datetime(row["title_last_attempt_at"]),
        "title_retry_at": _encode_datetime(row["title_retry_at"]),
        "title_last_error": row["title_last_error"],
        "title_dependency_incident_id": row["title_dependency_incident_id"],
        "first_user_message_preview": row["first_user_message_preview"],
        "last_visible_text_preview": row["last_visible_text_preview"],
        "transcript_revision": str(row["transcript_revision"]),
        "semantic_projection_version": int(row["semantic_projection_version"] or 0),
        "current_render_generation": row["current_render_generation"],
        "raw_state": str(row["raw_state"]),
        "render_state": str(row["render_state"]),
        "media_state": str(row["media_state"]),
        "missing_media_hashes": list(json.loads(str(row["missing_media_hashes_json"] or "[]"))),
        "notification_muted": bool(row["notification_muted"]),
        "origin_kind": row["origin_kind"],
        "hidden_from_default_timeline": bool(row["hidden_from_default_timeline"]),
        "user_hidden_from_timeline": bool(row["user_hidden_from_timeline"]),
        "user_hidden_at": _encode_datetime(row["user_hidden_at"]),
        "launch_actor": row["launch_actor"],
        "launch_surface": row["launch_surface"],
        "is_subagent": bool(row["is_subagent"]),
        "subagent_parent_provider_session_id": row["subagent_parent_provider_session_id"],
        "subagent_parent_session_id": row["subagent_parent_session_id"],
        "subagent_parent_tool_call_id": row["subagent_parent_tool_call_id"],
        "subagent_run_id": row["subagent_run_id"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _delete_bounded_live_session_state(connection, *, session_key: str, deleted_at: datetime) -> int:
    threads = LiveSessionThread.__table__
    aliases = LiveSessionThreadAlias.__table__
    runs = LiveSessionRun.__table__
    connections = LiveSessionConnection.__table__
    thread_ids = list(connection.execute(select(threads.c.id).where(threads.c.session_id == session_key)).scalars())
    run_ids = list(connection.execute(select(runs.c.id).where(runs.c.thread_id.in_(thread_ids))).scalars()) if thread_ids else []
    removed = 0
    if run_ids:
        removed += int(connection.execute(delete(connections).where(connections.c.run_id.in_(run_ids))).rowcount or 0)
        removed += int(connection.execute(delete(runs).where(runs.c.id.in_(run_ids))).rowcount or 0)
    if thread_ids:
        removed += int(connection.execute(delete(aliases).where(aliases.c.thread_id.in_(thread_ids))).rowcount or 0)
        removed += int(connection.execute(delete(threads).where(threads.c.id.in_(thread_ids))).rowcount or 0)
    for table in (
        LiveSessionCatalog.__table__,
        LiveTimelineCard.__table__,
        LiveSessionLaunchAttempt.__table__,
        LiveSession.__table__,
        LiveRuntimeState.__table__,
        LiveInteractionRequest.__table__,
        LiveControlLease.__table__,
        LiveLaunchReadiness.__table__,
        LiveSessionLivePreview.__table__,
        LiveMachineControlOperation.__table__,
        # Sent images first, then the sends: both hold what the user typed or attached.
        LiveSessionInputAttachment.__table__,
        LiveSessionInputReceipt.__table__,
    ):
        removed += int(connection.execute(delete(table).where(table.c.session_id == session_key)).rowcount or 0)
    connection.execute(
        update(LiveNotificationClientPresence.__table__)
        .where(LiveNotificationClientPresence.session_id == session_key)
        .values(session_id=None, updated_at=deleted_at)
    )
    connection.execute(
        update(LiveAPNSLiveActivityRegistration.__table__)
        .where(
            LiveAPNSLiveActivityRegistration.session_id == session_key,
            LiveAPNSLiveActivityRegistration.ended_at.is_(None),
        )
        .values(ended_at=deleted_at, updated_at=deleted_at)
    )
    return removed


def _render_generation_dto(row) -> dict[str, Any]:
    return {
        "generation_id": str(row["generation_id"]),
        "session_id": str(row["session_id"]),
        "parser_revision": str(row["parser_revision"]),
        "ordering_revision": str(row["ordering_revision"]),
        "state": str(row["state"]),
        "source_chain_hash": str(row["source_chain_hash"]),
        "object_count": int(row["object_count"]),
        "event_count": int(row["event_count"]),
        "first_order_key": row["first_order_key"],
        "last_order_key": row["last_order_key"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "updated_at": _encode_datetime(row["updated_at"]),
        "superseded_at": _encode_datetime(row["superseded_at"]),
    }


def _render_object_manifest_dto(row) -> dict[str, Any]:
    return {
        "object_id": str(row["object_id"]),
        "generation_id": str(row["generation_id"]),
        "session_id": str(row["session_id"]),
        "source_envelope_id": str(row["source_envelope_id"]),
        "object_hash": str(row["object_hash"]),
        "payload_hash": str(row["payload_hash"]),
        "object_path": str(row["object_path"]),
        "uncompressed_size": int(row["uncompressed_size"]),
        "compressed_size": int(row["compressed_size"]),
        "event_count": int(row["event_count"]),
        "user_messages": int(row["user_messages"]),
        "assistant_messages": int(row["assistant_messages"]),
        "tool_calls": int(row["tool_calls"]),
        "abandoned_events": int(row["abandoned_events"]) if row["abandoned_events"] is not None else None,
        "first_user_message_preview": row["first_user_message_preview"],
        "last_visible_text_preview": row["last_visible_text_preview"],
        "semantic_projection_version": int(row["semantic_projection_version"] or 0),
        "first_order_key": row["first_order_key"],
        "last_order_key": row["last_order_key"],
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "retirement_revision": str(row["retirement_revision"]) if row["retirement_revision"] is not None else None,
    }


def _media_object_dto(row) -> dict[str, Any]:
    return {
        "media_hash": str(row["media_hash"]),
        "state": str(row["state"]),
        "mime_type": row["mime_type"],
        "byte_size": int(row["byte_size"]) if row["byte_size"] is not None else None,
        "object_path": row["object_path"],
        "thumb_hash": row["thumb_hash"],
        "derived_from": row["derived_from"],
        "width": row["width"],
        "height": row["height"],
        "commit_seq": str(row["commit_seq"]),
        "observed_at": _encode_datetime(row["observed_at"]),
        "verified_at": _encode_datetime(row["verified_at"]),
        "deleted_at": _encode_datetime(row["deleted_at"]),
    }


def _media_ref_dto(row) -> dict[str, Any]:
    return {
        "id": int(row["id"]),
        "session_id": str(row["session_id"]),
        "media_hash": str(row["media_hash"]),
        "envelope_id": row["envelope_id"],
        "ref_key": str(row["ref_key"]),
        "state": str(row["state"]),
        "commit_seq": str(row["commit_seq"]),
        "created_at": _encode_datetime(row["created_at"]),
        "retired_at": _encode_datetime(row["retired_at"]),
        "deletion_revision": str(row["deletion_revision"]) if row["deletion_revision"] is not None else None,
    }


def _projector_state_dto(row) -> dict[str, Any]:
    return {
        "projector": str(row["projector"]),
        "session_id": str(row["session_id"]),
        "desired_revision": str(row["desired_revision"]),
        "completed_revision": str(row["completed_revision"]),
        "claimed_revision": str(row["claimed_revision"]) if row["claimed_revision"] is not None else None,
        "claim_token": row["claim_token"],
        "worker_id": row["worker_id"],
        "claim_expires_at": _encode_datetime(row["claim_expires_at"]),
        "status": str(row["status"]),
        "failure_count": int(row["failure_count"]),
        "last_error_code": row["last_error_code"],
        "last_error_message": row["last_error_message"],
        "retry_at": _encode_datetime(row["retry_at"]),
        "commit_seq": str(row["commit_seq"]),
        "updated_at": _encode_datetime(row["updated_at"]),
    }


def _raw_object_matches(row, immutable: dict[str, Any]) -> bool:
    for key, value in immutable.items():
        existing = row[key]
        if isinstance(value, datetime):
            if _as_aware_utc(existing) != value:
                return False
        elif existing != value:
            return False
    return True


def _source_epoch_conflict(connection, *, reason: str, **evidence: Any) -> dict[str, Any]:
    """Refuse an epoch admission and say why.

    The transport already carries this: `catalogd/server.py` forwards
    `conflict_details` into the 409's `details`. Nothing ever populated it, so
    every admission refusal reached the shipper as a bare "conflict" and the
    engine could only record the manifest probe that followed. Two envelopes
    blocked on 2026-08-04 were still unexplainable three days later for exactly
    this reason.

    Only identity the caller already owns goes into `evidence` — these rows are
    filtered by the caller's own tenant, machine, provider and source — so this
    reveals nothing about anyone else's epochs.
    """
    details: dict[str, Any] = {"reason": reason}
    details.update({key: value for key, value in evidence.items() if value is not None})
    return {
        "source_epoch_conflict": True,
        "conflict_details": details,
        "commit_seq": str(_current_commit_seq(connection)),
    }


def _opaque_source_ids_for_path(source_path: str) -> tuple[str, ...]:
    """Return storage identities for an absolute provider transcript path.

    The engine ships only its stable ``path-sha256`` identity.  The raw
    ``parentSession`` value remains the evidence on the child, so resolve it
    by applying the same hash rather than inventing an alias storage-v2 never
    sends.
    """

    if not source_path or not os.path.isabs(source_path):
        return ()
    candidates = (source_path, os.path.normpath(source_path))
    identities: list[str] = []
    for candidate in candidates:
        identity = f"path-sha256:{hashlib.sha256(candidate.encode()).hexdigest()}"
        if identity not in identities:
            identities.append(identity)
    return tuple(identities)


def _normalized_parent_source_id(source_path: str) -> str | None:
    """Return the indexed identity used for an absolute parent path."""

    identities = _opaque_source_ids_for_path(source_path)
    return identities[-1] if identities else None


# Heartbeats and appends resolve a session from its raw source identity several
# times per write. The raw side leads, pinned to the index that matches what the
# caller knows (machine, provider, source id); sessions are then checked by
# primary key. Letting the planner choose walked every session of the provider.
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
    connection,
    *,
    provider: str,
    opaque_source_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve one raw source identity in the owner/machine/provider scope."""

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


# The native-id resolver and its retired filter run on most envelope commits.
# Built once so each call binds values instead of rebuilding and re-keying the
# expression tree (about 8% of commit time).
_RETIRED_SESSIONS_AMONG = select(StorageSession.__table__.c.session_id).where(
    StorageSession.__table__.c.session_id.in_(bindparam("session_ids", expanding=True)),
    # The store's canonical retired test: a render retirement (a relinked
    # legacy twin) keeps its raw_state.
    or_(StorageSession.__table__.c.raw_state == "retired", StorageSession.__table__.c.render_state == "retired"),
)

_SESSIONS_BY_NATIVE_ALIAS = (
    select(LiveSessionThread.__table__.c.session_id)
    .select_from(
        LiveSessionThreadAlias.__table__.join(
            LiveSessionThread.__table__, LiveSessionThread.__table__.c.id == LiveSessionThreadAlias.__table__.c.thread_id
        )
    )
    .where(LiveSessionThreadAlias.__table__.c.provider == bindparam("provider"))
    .where(LiveSessionThreadAlias.__table__.c.alias_kind == "provider_session_id")
    .where(LiveSessionThreadAlias.__table__.c.alias_value == bindparam("provider_session_id"))
    .where(
        or_(
            select(StorageSession.__table__.c.session_id)
            .where(
                StorageSession.__table__.c.session_id == LiveSessionThread.__table__.c.session_id,
                StorageSession.__table__.c.owner_id == bindparam("owner_id"),
                StorageSession.__table__.c.machine_id == bindparam("machine_id"),
            )
            .exists(),
            select(LiveSession.__table__.c.session_id)
            .where(
                LiveSession.__table__.c.session_id == LiveSessionThread.__table__.c.session_id,
                LiveSession.__table__.c.owner_id == bindparam("owner_id"),
                LiveSession.__table__.c.machine_id == bindparam("machine_id"),
            )
            .exists(),
        )
    )
    .distinct()
)

_SESSIONS_BY_NATIVE_ID = select(StorageSession.__table__.c.session_id).where(
    StorageSession.__table__.c.provider_session_id == bindparam("provider_session_id"),
    StorageSession.__table__.c.owner_id == bindparam("owner_id"),
    StorageSession.__table__.c.machine_id == bindparam("machine_id"),
    StorageSession.__table__.c.provider == bindparam("provider"),
)


def _without_retired_sessions(connection, session_ids: set[str]) -> set[str]:
    """Drop retired sessions: a retired session is never a parent.

    A source replacement retires the predecessor session but keeps its row,
    which still carries the same native id and source aliases as its
    successor. Counting it made every parent of a replaced source ambiguous,
    so its subagents never bound and every append of the parent re-resolved
    them inside the catalog writer (~0.9 s holds on david010, 2026-10-08).
    """

    if not session_ids:
        return session_ids
    retired = {str(row[0]) for row in connection.execute(_RETIRED_SESSIONS_AMONG, {"session_ids": sorted(session_ids)}).all()}
    return session_ids - retired


def _resolve_session_id_by_provider_session_id(
    connection,
    *,
    provider: str,
    provider_session_id: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve one native id only inside an unambiguous owner/machine scope."""

    if owner_id is None or not provider_session_id:
        return None
    scope = {"provider": provider, "provider_session_id": provider_session_id, "owner_id": str(owner_id), "machine_id": machine_id}
    session_ids = {str(row[0]) for row in connection.execute(_SESSIONS_BY_NATIVE_ALIAS, scope).all()}
    session_ids.update(str(row[0]) for row in connection.execute(_SESSIONS_BY_NATIVE_ID, scope).all())
    storage_table = StorageSession.__table__
    # Storage-v2 sessions do not necessarily have a live thread (and therefore
    # cannot have a LiveSessionThreadAlias). OpenCode preserves the parent's
    # native id in the parent's delegation.spawn fact metadata instead. Resolve
    # that durable source evidence in the same owner/machine/provider scope.
    fact_table = SessionProviderFact.__table__
    # Only OpenCode keeps the parent's native id in delegation.spawn facts. The
    # match is a LIKE over the JSON payload, which no index serves, so other
    # providers must not pay a fact-table scan for evidence they never write.
    fact_rows = (
        []
        if provider.strip().lower() != "opencode"
        else connection.execute(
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
    )
    session_ids.update(str(row[0]) for row in fact_rows)
    session_ids = _without_retired_sessions(connection, session_ids)
    return next(iter(session_ids)) if len(session_ids) == 1 else None


def _resolve_session_id_by_source_path(
    connection,
    *,
    provider: str,
    source_path: str,
    owner_id: str | None,
    machine_id: str,
) -> str | None:
    """Resolve a path through raw identity or an existing scoped binding.

    Storage-v2 persists ``path-sha256`` in the raw envelope and does not send
    a source-path alias. A live binding signal may nevertheless have written
    one before ingest, so accept either representation but bind only when the
    union has exactly one durable session; ambiguity stays unknown.
    """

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


def _bind_orphan_subagents_to_parent(
    connection,
    *,
    provider: str,
    session_key: str,
    alias_values: list[str],
    parent_source_id: str | None,
    owner_id: str | None,
    machine_id: str,
    commit_seq: int,
    commit_time,
) -> int:
    """Adopt indexed same-scope children after a unique parent resolution."""

    if owner_id is None:
        return 0
    source_parent = (
        _resolve_session_id_by_source_id(
            connection,
            provider=provider,
            opaque_source_id=parent_source_id,
            owner_id=owner_id,
            machine_id=machine_id,
        )
        if parent_source_id is not None
        else None
    )
    source_match = source_parent == session_key
    if not source_match and not alias_values:
        return 0
    session_table = StorageSession.__table__
    # One select per pointer kind, each pinned to its own selective index. As
    # one OR the planner chose subagent_parent_session_id IS NULL, true for
    # almost every session, and walked them all on every append (17 ms on
    # david010); without fresh statistics it picks ix_sessions_owner_id, which
    # one owner's catalog also walks end to end. INDEXED BY holds either way.
    scope = {"provider": provider, "owner_id": str(owner_id), "machine_id": machine_id, "session_key": session_key}
    orphan_rows = []
    if source_match:
        orphan_rows.extend(connection.execute(_ORPHANS_BY_PARENT_SOURCE, {**scope, "parent_source_id": parent_source_id}).all())
    if alias_values:
        orphan_rows.extend(connection.execute(_ORPHANS_BY_PARENT_NATIVE_ID, {**scope, "alias_values": list(alias_values)}).all())
    if not orphan_rows:
        return 0
    bound = 0
    for child_session_id, parent_pointer, child_source_id in orphan_rows:
        if source_match and child_source_id == parent_source_id:
            should_bind = True
        else:
            parent_pointer = str(parent_pointer or "").strip()
            should_bind = (
                bool(parent_pointer)
                and _resolve_session_id_by_provider_session_id(
                    connection,
                    provider=provider,
                    provider_session_id=parent_pointer,
                    owner_id=owner_id,
                    machine_id=machine_id,
                )
                == session_key
            )
        if not should_bind:
            continue
        bound += int(
            connection.execute(
                update(session_table)
                .where(
                    session_table.c.session_id == str(child_session_id),
                    session_table.c.subagent_parent_session_id.is_(None),
                )
                .values(subagent_parent_session_id=session_key, commit_seq=commit_seq, updated_at=commit_time)
            ).rowcount
            or 0
        )
    return bound


def adopt_orphan_subagents_once(engine) -> int:
    """Once per catalog, bind orphan subagents whose parent now resolves.

    A parent adopts its orphans only while it commits. Subagents that named a
    parent made ambiguous by a retired predecessor session never bound, and a
    parent that has since gone quiet will not commit again to adopt them. This
    pass resolves each orphan's parent pointer with the same rules a commit
    uses and binds the unambiguous ones. It is a data reconciliation gated by
    its own ``catalog_meta`` marker, so the catalog schema contract does not
    move.
    """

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
            # The same evidence and order a commit uses: the native pointer
            # first, then the raw source identity.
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
                # OMP names its parent by an absolute session-file path.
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
            # A lineage write like any other: one catalog commit for the pass,
            # stamped on every row it binds, so readers see a new version.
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


def release_human_roots_from_worker_flag_once(engine) -> int:
    """Once per catalog, clear the worker flag a merged worker left on a root.

    A worker inherits its parent's managed session id. Until the engine refused
    that id, a worker transcript (an OMP task file, an Antigravity
    ``invoke_subagent`` child) could ship under its parent's session, and its
    ``is_subagent`` fact then marked the parent a worker and hid it. The rows it
    left are exact: a session a person launched from a shell or the UI, flagged
    a worker, with no parent edge of any kind. A real worker carries at least
    the native pointer to its parent; a person's launch is a root. Visibility is
    recomputed through the one policy, so any other hiding reason still holds.
    """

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
            # Search carries its own copy of the visibility; re-project it.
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


def _active_session_ids(connection, *, limit: int, days_back: int, observed_at: datetime) -> list[str]:
    live = LiveSession.__table__
    catalog = LiveSessionCatalog.__table__
    cutoff = observed_at - timedelta(days=days_back)
    rows = connection.execute(
        select(live.c.session_id)
        .join(catalog, catalog.c.session_id == live.c.session_id)
        .where(
            live.c.state.notin_(("missing", "ended")),
            catalog.c.user_hidden_from_timeline == 0,
            live.c.last_seen_at >= cutoff,
        )
        .order_by(live.c.last_seen_at.desc(), live.c.updated_at.desc(), live.c.session_id.desc())
        .limit(limit)
    ).all()
    return [str(row[0]) for row in rows]


# A repair statement names at most this many sessions, well under SQLite's
# bound-parameter limit, so a whole-corpus backfill (a bumped embedding
# identity) still runs as primary-key probes instead of one oversized IN.
_PROJECTOR_REPAIR_BATCH = 500

# Sessions per read snapshot in the render-staleness scan.
_PROJECTOR_SCAN_CHUNK = 2000


@dataclass(frozen=True)
class ProjectorRepairPlan:
    """Sessions a read-snapshot scan found needing projector-ledger repair."""

    eligible_sessions: int
    irrelevant_semantic: tuple[str, ...]
    missing_semantic: tuple[str, ...]
    missing_search: tuple[str, ...]
    missing_embeddings: tuple[str, ...]
    stale_render: tuple[str, ...]
    misaligned_embeddings: tuple[str, ...]
    retired: tuple[str, ...]

    def is_empty(self) -> bool:
        return not (
            self.irrelevant_semantic
            or self.missing_semantic
            or self.missing_search
            or self.missing_embeddings
            or self.stale_render
            or self.misaligned_embeddings
            or self.retired
        )


def _projector_repair_predicates() -> SimpleNamespace:
    """The predicates shared by the repair scan and the write that re-checks it."""

    sessions = StorageSession.__table__
    states = ProjectorState.__table__
    tombstones = LiveSessionTombstone.__table__
    eligible = (
        ~select(tombstones.c.session_id).where(tombstones.c.session_id == sessions.c.session_id).exists(),
        sessions.c.current_render_generation.is_not(None),
        sessions.c.render_state == "ready",
    )
    # search-v2 reads render objects frozen at its claimed revision. A
    # re-render that committed a newer current generation without raising
    # this target left the snapshot empty: the projector published zero
    # objects and recorded the session complete. On the 2026-09-24 owner
    # catalog 15,442 of 40,222 sessions were behind their generation, served
    # only from a search.db built before the re-render, and a rebuild dropped
    # them silently. Raise the target to the newest revision of the session's
    # current render; embeddings follow via the alignment below.
    # The render objects themselves were rewritten too, past both the session
    # and generation revisions, so the target is the newest of the three: the
    # first fix (session revision) still froze one 2,373-object session at 168
    # visible objects.
    render_objects = RenderObject.__table__
    current_generation_revision = func.max(
        sessions.c.commit_seq,
        func.coalesce(
            select(RenderGeneration.__table__.c.commit_seq)
            .where(RenderGeneration.__table__.c.generation_id == sessions.c.current_render_generation)
            .scalar_subquery(),
            0,
        ),
        func.coalesce(
            select(func.max(render_objects.c.commit_seq))
            .where(render_objects.c.generation_id == sessions.c.current_render_generation)
            .scalar_subquery(),
            0,
        ),
    )
    session_revision = (
        select(current_generation_revision)
        .where(
            sessions.c.session_id == states.c.session_id,
            *eligible,
            current_generation_revision > states.c.desired_revision,
        )
        .scalar_subquery()
    )
    search_alignment = states.alias("search_alignment")
    search_revision = (
        select(search_alignment.c.desired_revision)
        .where(
            search_alignment.c.projector == "search-v2",
            search_alignment.c.session_id == states.c.session_id,
        )
        .scalar_subquery()
    )
    retired_revision = (
        select(sessions.c.commit_seq)
        .where(sessions.c.session_id == states.c.session_id, sessions.c.render_state == "retired")
        .scalar_subquery()
    )
    search_rows = states.alias("embedding_seed_search")
    return SimpleNamespace(
        sessions=sessions,
        states=states,
        search_rows=search_rows,
        eligible=eligible,
        irrelevant_semantic=(
            states.c.projector == SEMANTIC_PROJECTOR_ID,
            states.c.session_id.in_(select(sessions.c.session_id).where(func.lower(sessions.c.provider) != "claude")),
        ),
        semantic_candidates=(
            *eligible,
            func.lower(sessions.c.provider) == "claude",
            sessions.c.semantic_projection_version < 1,
        ),
        embedding_seed=(search_rows.c.projector == "search-v2",),
        session_revision=session_revision,
        stale_render=(states.c.projector == "search-v2", session_revision.is_not(None)),
        # The same rows as ``stale_render``, as a join that computes the
        # revision once per session. The scalar subquery above evaluates it
        # for the column and again for its WHERE; the scan uses this form and
        # the write keeps the subquery because it needs the value.
        stale_render_scan=(
            states.c.projector == "search-v2",
            states.c.session_id == sessions.c.session_id,
            *eligible,
            current_generation_revision > states.c.desired_revision,
        ),
        search_revision=search_revision,
        alignment=(
            states.c.projector == EMBEDDING_PROJECTOR_ID,
            search_revision.is_not(None),
            states.c.desired_revision != search_revision,
        ),
        retired_revision=retired_revision,
        retired=(
            states.c.projector.in_(KNOWN_PROJECTORS),
            retired_revision.is_not(None),
            states.c.desired_revision < retired_revision,
        ),
    )


# Every commit with a native id reads the newest delegation.spawn facts in its
# owner/machine/provider scope. Walk ix_session_provider_facts_kind_at newest
# first and check each fact's scope by primary key, so the read stops at the
# limit. As a join the planner started from every session of the provider and
# sorted all their spawn facts (22.7 ms for claude on david010 with 290 spawn
# facts, ~300 ms with ~100k); the index's trailing columns are the full ORDER BY.
_NEWEST_SCOPED_SPAWN_FACTS = text(
    """
    SELECT f.payload_json, f.source_position, f.at, f.session_id
    FROM session_provider_facts AS f INDEXED BY ix_session_provider_facts_kind_at
    WHERE f.kind = 'delegation.spawn'
      AND f.session_id != :session_id
      AND EXISTS (
        SELECT 1 FROM sessions AS s
        WHERE s.session_id = f.session_id
          AND s.owner_id = :owner_id AND s.machine_id = :machine_id AND s.provider = :provider
      )
    ORDER BY f.at DESC, f.source_position DESC, f.id DESC
    LIMIT :limit
    """
)

_ORPHAN_SCOPE = """
      AND provider = :provider AND owner_id = :owner_id AND machine_id = :machine_id
      AND subagent_parent_session_id IS NULL AND session_id != :session_key
"""

_ORPHANS_BY_PARENT_SOURCE = text(
    "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id "
    "FROM sessions INDEXED BY ix_sessions_subagent_parent_source_id "
    "WHERE subagent_parent_source_id = :parent_source_id" + _ORPHAN_SCOPE
)

_ORPHANS_BY_PARENT_NATIVE_ID = text(
    "SELECT session_id, subagent_parent_provider_session_id, subagent_parent_source_id "
    "FROM sessions INDEXED BY ix_sessions_subagent_parent_provider_session_id "
    "WHERE subagent_parent_provider_session_id IN :alias_values "
    "AND subagent_parent_source_id IS NULL" + _ORPHAN_SCOPE
).bindparams(bindparam("alias_values", expanding=True))

# Every claim poll looks its token up. The production catalog's planner
# statistics predate most of its rows and say all 196 rows share one
# claim_token value, so SQLite scanned the projector (28 ms on the frozen
# owner catalog) instead of probing this index (0.01 ms). A capped ANALYZE
# misjudges it the same way; INDEXED BY holds whatever the statistics say.
_PROJECTOR_ROWS_BY_CLAIM_TOKEN = text(
    f"""
    SELECT {", ".join(column.name for column in ProjectorState.__table__.c)}
    FROM projector_state INDEXED BY ix_projector_state_claim_token
    WHERE claim_token = :claim_token AND projector = :projector
    ORDER BY session_id
    """
).columns(*ProjectorState.__table__.c)

# The same eligibility as claim_projector_lag's predicates for search-v2 (no
# tombstone filter for that projector). CROSS JOIN pins sessions as the outer
# loop, so SQLite walks ix_sessions_last_activity_at instead of sorting. The
# select list is named, not p.*: .columns() maps by position, and a long-lived
# database's physical column order differs from the model's once startup has
# auto-added columns.
_PROJECTOR_STATE_SELECT_LIST = ", ".join(f"p.{column.name}" for column in ProjectorState.__table__.c)

_SEARCH_CLAIM_NEWEST_FIRST_WALK = (
    text(
        f"""
        SELECT {_PROJECTOR_STATE_SELECT_LIST}, s.last_activity_at AS walk_activity_at
        FROM sessions AS s CROSS JOIN projector_state AS p
          ON p.projector = 'search-v2' AND p.session_id = s.session_id
        WHERE p.desired_revision > p.completed_revision
          AND (p.claim_expires_at IS NULL OR p.claim_expires_at <= :now)
          AND (p.retry_at IS NULL OR p.retry_at <= :now)
          AND (:floor IS NULL OR s.last_activity_at <= :floor)
        ORDER BY s.last_activity_at DESC
        LIMIT :row_limit
        """
    )
    .bindparams(bindparam("now", type_=DateTime()), bindparam("floor", type_=DateTime()))
    .columns(*ProjectorState.__table__.c, column("walk_activity_at", DateTime()))
)
