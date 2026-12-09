"""CatalogStore: session reads: timeline, detail, shadow state, provider facts, visibility and aliases."""

from __future__ import annotations

import functools
import re
import threading
from collections.abc import Mapping
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from typing import NamedTuple
from uuid import UUID

from sqlalchemy import Connection
from sqlalchemy import DateTime
from sqlalchemy import Integer
from sqlalchemy import and_
from sqlalchemy import bindparam
from sqlalchemy import case
from sqlalchemy import func
from sqlalchemy import or_
from sqlalchemy import select
from sqlalchemy import union_all
from sqlalchemy import update
from sqlalchemy.orm import Session

from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import catalog_meta
from zerg.catalogd.state_writer import MAX_HEADS_PER_FAMILY
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import _current_commit_seq
from zerg.catalogd.state_writer import read_typed_session_heads
from zerg.catalogd.state_writer import read_typed_sessions_heads
from zerg.catalogd.store_mixins._common import _CONSOLE_TURN_FRESHNESS
from zerg.catalogd.store_mixins._common import MACHINE_ENROLLMENT_LIMIT
from zerg.catalogd.store_mixins._common import SHADOW_STATE_HEALTH_SAMPLE_LIMIT
from zerg.catalogd.store_mixins._common import SHADOW_STATE_HEALTH_WINDOW
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _decode_json_object
from zerg.catalogd.store_mixins._common import _delegation_payload
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.catalogd.store_mixins._common import _non_negative_int
from zerg.catalogd.store_mixins._common import _parse_iso_utc
from zerg.catalogd.store_mixins._common import _read_snapshot
from zerg.catalogd.store_mixins._common import _StageTimer
from zerg.catalogd.store_mixins._common import _write_transaction
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_DELEGATION_FACT_LIMIT
from zerg.catalogd.store_mixins._provider_facts import _delegation_fact_rows
from zerg.catalogd.store_mixins._provider_facts import _insert_provider_facts
from zerg.catalogd.store_mixins._provider_facts import _provider_fact_rows
from zerg.catalogd.store_mixins._runtime_delegation import _attach_delegation_children
from zerg.catalogd.store_mixins._runtime_delegation import _enrich_subagent_child_stats
from zerg.catalogd.store_mixins._runtime_delegation import _reconcile_delegation_from_task_notifications
from zerg.catalogd.store_mixins._runtime_delegation import _subagent_native_variants
from zerg.catalogd.store_mixins._session_facts import _assemble_session_facts
from zerg.catalogd.store_mixins._storage_render import _active_session_ids
from zerg.catalogd.store_mixins._storage_render import _advance_transcript_revision
from zerg.catalogd.store_mixins._timeline_visibility import _empty_human_helm_is_shown
from zerg.catalogd.store_mixins._timeline_visibility import _has_durable_timeline_content
from zerg.catalogd.store_mixins._timeline_visibility import _sent_console_session_is_shown
from zerg.catalogd.store_mixins._timeline_visibility import _summarize_machine_activity_rows
from zerg.catalogd.store_mixins._timeline_visibility import _timeline_current_work_is_open
from zerg.catalogd.store_mixins._timeline_visibility import _timeline_possibly_open_session_ids
from zerg.models.live_store import LiveDeviceToken
from zerg.models.live_store import LiveHeartbeatStamp
from zerg.models.live_store import LiveResumeContract
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionLaunchAttempt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.provider_contract.session_title import sanitize_timeline_title
from zerg.provider_contract.session_visibility_policy import SessionVisibilityFacts
from zerg.provider_contract.session_visibility_policy import effective_system_hidden_clause
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.provider_contract.session_visibility_policy import primary_worker_only_clause
from zerg.provider_contract.session_visibility_policy import visible_in_test_scope

# ---------------------------------------------------------------------------
# Timeline list statements, built once per shape
# ---------------------------------------------------------------------------
#
# The timeline statement is a union of two candidate selects with a dozen
# correlated predicates. Building it as a SQLAlchemy expression and generating
# its cache key cost ~30 ms of Python per read on the dogfood catalog, while
# SQLite ran its 23 statements in 0.6 ms (2026-11-30, read-only measurement).
# The stream refreshes a session with exactly this read on every wake, so each
# statement is now built once per shape (which filters are set, which mode),
# with every value bound at execution: the clock, the window start, the ids,
# the owner and the filter values. A reused statement keeps its memoized
# cache key, so the engine's compiled cache answers it at once.
#
# ``_TIMELINE_STATEMENTS_BOUND = False`` builds the same statements with the
# values inlined, as every read did before; the differential tests compare the
# two. A title search always builds that way: its terms are part of the SQL.


class _TimelineShape(NamedTuple):
    """Everything about a timeline read that changes its SQL, and nothing else."""

    mode: str  # "page", "title" or "machine"
    targeted: bool
    windowed: bool
    include_test: bool
    hide_autonomous: bool
    include_automation: bool
    include_hidden: bool
    project: bool
    provider: bool
    environment: bool
    device_id: bool
    owner_scoped: bool


class _TimelineValues(NamedTuple):
    """The values a timeline statement reads: Python values, or bound parameters."""

    observed_at: Any
    console_fresh_after: Any
    since: Any
    session_ids: Any
    possibly_open_ids: Any
    project: Any
    provider: Any
    environment: Any
    device_id: Any
    owner_text: Any
    owner_id: Any
    limit: Any
    offset: Any
    title_terms: tuple[str, ...] = ()

    def params(self) -> dict[str, Any]:
        """Execution parameters for the statements built with ``_BOUND_TIMELINE_VALUES``."""

        return {
            "observed_at": self.observed_at,
            "console_fresh_after": self.console_fresh_after,
            "since": self.since,
            "session_ids": list(self.session_ids) if self.session_ids is not None else [],
            "possibly_open_ids": list(self.possibly_open_ids) if self.possibly_open_ids is not None else [],
            "project": self.project,
            "provider": self.provider,
            "environment": self.environment,
            "device_id": self.device_id,
            "owner_text": self.owner_text,
            "owner_id": self.owner_id,
            "limit": self.limit,
            "offset": self.offset,
        }


# Typed exactly as the inlined values were: every datetime these predicates
# compare against is a DateTime(timezone=True) column (or julianday() of the
# clock), and SQLite's DateTime bind format is the same either way. Untyped
# parameters take the type of the column they are compared with, as an
# inlined value does.
_BOUND_TIMELINE_VALUES = _TimelineValues(
    observed_at=bindparam("observed_at", type_=DateTime(timezone=True)),
    console_fresh_after=bindparam("console_fresh_after", type_=DateTime(timezone=True)),
    since=bindparam("since", type_=DateTime(timezone=True)),
    session_ids=bindparam("session_ids", expanding=True),
    possibly_open_ids=bindparam("possibly_open_ids", expanding=True),
    project=bindparam("project"),
    provider=bindparam("provider"),
    environment=bindparam("environment"),
    device_id=bindparam("device_id"),
    owner_text=bindparam("owner_text"),
    owner_id=bindparam("owner_id"),
    limit=bindparam("limit", type_=Integer()),
    offset=bindparam("offset", type_=Integer()),
)

_TIMELINE_STATEMENTS_BOUND = True


class _TimelineStatements(NamedTuple):
    page: Any = None
    count: Any = None
    title: Any = None
    machine: Any = None


def _timeline_possibly_open_statement(shape: _TimelineShape, v: _TimelineValues) -> Any:
    return _timeline_possibly_open_session_ids(
        observed_at=v.observed_at,
        session_ids=v.session_ids if shape.targeted else None,
        console_fresh_after=v.console_fresh_after,
    )


def _timeline_statements(shape: _TimelineShape, v: _TimelineValues) -> _TimelineStatements:
    """The timeline candidate set and the statement(s) its mode runs over it.

    ``list_session_timeline`` documents the rules; this only builds them.
    """

    card = LiveTimelineCard.__table__
    catalog = LiveSessionCatalog.__table__
    storage = StorageSession.__table__
    tombstones = LiveSessionTombstone.__table__
    legacy_activity_at = func.coalesce(card.c.last_activity_at, card.c.started_at)
    storage_activity_at = func.coalesce(storage.c.last_activity_at, storage.c.started_at)
    # Current work is admitted by predicate, not by rank: a session the
    # served state calls open (including Console sessions not yet marked Done)
    # must survive the recency window and the page cut no matter how quiet its
    # transcript is.
    legacy_open = _timeline_current_work_is_open(
        session_id=card.c.session_id,
        thread_id=catalog.c.primary_thread_id,
        observed_at=v.observed_at,
        possibly_open_ids=v.possibly_open_ids,
        console_fresh_after=v.console_fresh_after,
    )
    storage_open = _timeline_current_work_is_open(
        session_id=storage.c.session_id,
        thread_id=catalog.c.primary_thread_id,
        observed_at=v.observed_at,
        possibly_open_ids=v.possibly_open_ids,
        console_fresh_after=v.console_fresh_after,
    )
    legacy_where = [
        or_(legacy_activity_at >= v.since, legacy_open) if shape.windowed else True,
        ~select(storage.c.session_id).where(storage.c.session_id == card.c.session_id).exists(),
    ]
    storage_where = [
        or_(storage_activity_at >= v.since, storage_open) if shape.windowed else True,
        ~select(tombstones.c.session_id).where(tombstones.c.session_id == storage.c.session_id).exists(),
    ]
    if shape.mode != "machine":
        # A linear cross-device continuation chain renders as a single thread
        # card (the head segment) in the sidebar and title search; keep
        # explicit branches (`branch_kind == "fork"`) separate.
        thread_tbl = LiveSessionThread.__table__
        legacy_where.append(
            ~select(thread_tbl.c.id)
            .where(
                thread_tbl.c.parent_session_id == card.c.session_id,
                thread_tbl.c.branch_kind == "continuation",
                thread_tbl.c.is_primary == 1,
                ~select(tombstones.c.session_id).where(tombstones.c.session_id == thread_tbl.c.session_id).exists(),
            )
            .exists()
        )
        storage_where.append(
            ~select(thread_tbl.c.id)
            .where(
                thread_tbl.c.parent_session_id == storage.c.session_id,
                thread_tbl.c.branch_kind == "continuation",
                thread_tbl.c.is_primary == 1,
                ~select(tombstones.c.session_id).where(tombstones.c.session_id == thread_tbl.c.session_id).exists(),
            )
            .exists()
        )
    if not shape.include_hidden:
        legacy_where.append(card.c.user_hidden_from_timeline == 0)
        storage_where.append(storage.c.user_hidden_from_timeline == 0)
    if shape.targeted:
        legacy_where.append(card.c.session_id.in_(v.session_ids))
        storage_where.append(storage.c.session_id.in_(v.session_ids))
    # Storage-v2 providers do not always repeat launch identity in
    # their native transcript metadata. The live catalog is the
    # authoritative identity for a managed session, so a durable
    # storage row with a NULL project/machine/provenance must still
    # survive the same filtered timeline request as its live shell.
    storage_project = func.coalesce(catalog.c.project, storage.c.project)
    storage_provider = func.coalesce(catalog.c.provider, storage.c.provider)
    storage_environment = func.coalesce(catalog.c.environment, storage.c.environment)
    storage_device = func.coalesce(catalog.c.device_id, storage.c.machine_id)
    storage_launch_actor = func.coalesce(catalog.c.launch_actor, storage.c.launch_actor)
    storage_launch_surface = func.coalesce(catalog.c.launch_surface, storage.c.launch_surface)
    legacy_empty_shown = and_(
        catalog.c.launch_actor == "human_shell",
        catalog.c.launch_surface == "terminal",
        _empty_human_helm_is_shown(
            session_id=card.c.session_id,
            thread_id=catalog.c.primary_thread_id,
            observed_at=v.observed_at,
            possibly_open_ids=v.possibly_open_ids,
            prefix="legacy_empty",
        ),
    )
    storage_empty_shown = and_(
        storage_launch_actor == "human_shell",
        storage_launch_surface == "terminal",
        _empty_human_helm_is_shown(
            session_id=storage.c.session_id,
            thread_id=catalog.c.primary_thread_id,
            observed_at=v.observed_at,
            possibly_open_ids=v.possibly_open_ids,
            prefix="storage_empty",
        ),
    )
    # Policy visibility is independent from shell readiness. Content
    # may enter history; a zero-content human Helm is admitted only
    # while the canonical heads would place it in Open, or once its
    # provider failed before writing anything. A Console session is
    # admitted from its first message: Longhouse holds that message
    # before the provider writes any transcript.
    legacy_where.append(
        or_(
            _has_durable_timeline_content(card),
            legacy_empty_shown,
            _sent_console_session_is_shown(session_id=card.c.session_id, prefix="legacy_empty"),
        )
    )
    storage_where.append(
        or_(
            _has_durable_timeline_content(storage),
            storage_empty_shown,
            _sent_console_session_is_shown(session_id=storage.c.session_id, prefix="storage_empty"),
        )
    )
    if shape.project:
        legacy_where.append(card.c.project == v.project)
        storage_where.append(storage_project == v.project)
    if shape.provider:
        legacy_where.append(card.c.provider == v.provider)
        storage_where.append(storage_provider == v.provider)
    if shape.environment:
        legacy_where.append(card.c.environment == v.environment)
        storage_where.append(storage_environment == v.environment)
    elif not shape.include_test and not shape.include_automation and not shape.include_hidden:
        legacy_where.append(card.c.environment.notin_(("test", "e2e")))
        storage_where.append(storage_environment.notin_(("test", "e2e")))
    if shape.device_id:
        legacy_where.append(card.c.device_id == v.device_id)
        storage_where.append(storage_device == v.device_id)
    if shape.hide_autonomous and not shape.include_hidden:
        legacy_where.append(
            or_(
                card.c.user_messages > 0,
                card.c.archive_state == "pending",
                card.c.launch_actor == "human_ui",
                card.c.launch_surface.in_(("web", "ios", "api")),
                legacy_empty_shown,
            )
        )
        storage_where.append(
            or_(
                storage.c.user_messages > 0,
                storage_launch_actor == "human_ui",
                storage_launch_surface.in_(("web", "ios", "api")),
                storage_empty_shown,
            )
        )
    if not shape.include_automation and not shape.include_hidden:
        legacy_worker_only = primary_worker_only_clause(card, LiveSessionThread.__table__)
        storage_worker_only = primary_worker_only_clause(storage, LiveSessionThread.__table__)
        legacy_where.append(
            ~or_(
                effective_system_hidden_clause(
                    card,
                    include_test=shape.include_test,
                    worker_only_evidence=legacy_worker_only,
                ),
                effective_system_hidden_clause(
                    catalog,
                    include_test=shape.include_test,
                    worker_only_evidence=legacy_worker_only,
                ),
            )
        )
        storage_where.append(
            ~or_(
                effective_system_hidden_clause(
                    storage,
                    include_test=shape.include_test,
                    worker_only_evidence=storage_worker_only,
                ),
                effective_system_hidden_clause(
                    catalog,
                    include_test=shape.include_test,
                    worker_only_evidence=storage_worker_only,
                ),
            )
        )
    if shape.owner_scoped:
        # The detail read's ownership rule (_resolve_session_owner_id):
        # the live-session owner when one is bound, else the one owner
        # its Helm launch attempts name. Between launch and the Machine
        # Agent's first lease heartbeat the attempt is the only owner a
        # managed session has, and the detail page already serves it.
        attempt = LiveSessionLaunchAttempt.__table__
        live_owner_bound = (
            select(LiveSession.session_id).where(LiveSession.session_id == card.c.session_id, LiveSession.owner_id.is_not(None)).exists()
        )
        legacy_where.append(
            or_(
                select(LiveSession.session_id)
                .where(
                    LiveSession.session_id == card.c.session_id,
                    LiveSession.owner_id == v.owner_text,
                )
                .exists(),
                and_(
                    ~live_owner_bound,
                    select(attempt.c.session_id)
                    .where(attempt.c.session_id == card.c.session_id, attempt.c.owner_id == v.owner_id)
                    .exists(),
                    ~select(attempt.c.session_id)
                    .where(
                        attempt.c.session_id == card.c.session_id,
                        attempt.c.owner_id.is_not(None),
                        attempt.c.owner_id != v.owner_id,
                    )
                    .exists(),
                ),
            )
        )
        # Storage-v2 ingest may not carry the machine token's owner
        # binding, while the managed lease has already bound the
        # session in the live store. Match the detail/read ownership
        # rule: live ownership wins, with storage ownership as the
        # fallback for sessions that have no live row yet.
        storage_owner = func.coalesce(LiveSession.__table__.c.owner_id, storage.c.owner_id)
        storage_where.append(storage_owner == v.owner_text)

    legacy_title = func.coalesce(
        func.nullif(catalog.c.anchor_title, ""), func.nullif(card.c.summary_title, ""), card.c.first_user_message_preview, ""
    )
    storage_title = func.coalesce(
        func.nullif(storage.c.anchor_title, ""), func.nullif(storage.c.summary_title, ""), storage.c.first_user_message_preview, ""
    )
    if shape.mode == "title":
        for term in v.title_terms:
            legacy_where.append(func.lower(legacy_title).contains(term.lower(), autoescape=True))
            storage_where.append(func.lower(storage_title).contains(term.lower(), autoescape=True))
        # A search range is strict; unlike an ordinary timeline, unread
        # or current work cannot escape the range the caller requested.
        if shape.windowed:
            legacy_where.append(legacy_activity_at >= v.since)
            storage_where.append(storage_activity_at >= v.since)

    joined = card.join(catalog, catalog.c.session_id == card.c.session_id)
    storage_joined = storage.outerjoin(catalog, catalog.c.session_id == storage.c.session_id).outerjoin(
        LiveSession.__table__, LiveSession.__table__.c.session_id == storage.c.session_id
    )
    candidates = union_all(
        select(
            card.c.session_id.label("session_id"),
            legacy_activity_at.label("order_at"),
            legacy_title.label("title"),
            card.c.project.label("project"),
            card.c.provider.label("provider"),
            card.c.device_id.label("device_id"),
            card.c.environment.label("environment"),
            card.c.started_at.label("started_at"),
            card.c.user_messages.label("user_messages"),
            case((legacy_open, 1), else_=0).label("open_now"),
        )
        .select_from(joined)
        .where(*legacy_where),
        select(
            storage.c.session_id.label("session_id"),
            storage_activity_at.label("order_at"),
            storage_title.label("title"),
            storage_project.label("project"),
            storage_provider.label("provider"),
            storage_device.label("device_id"),
            storage_environment.label("environment"),
            storage.c.started_at.label("started_at"),
            storage.c.user_messages.label("user_messages"),
            case((storage_open, 1), else_=0).label("open_now"),
        )
        .select_from(storage_joined)
        .where(*storage_where),
    ).subquery()

    if shape.mode == "title":
        return _TimelineStatements(
            title=select(candidates).order_by(candidates.c.order_at.desc(), candidates.c.session_id.asc()).limit(v.limit)
        )
    if shape.mode == "machine":
        return _TimelineStatements(
            machine=select(
                candidates.c.session_id,
                candidates.c.device_id,
                candidates.c.order_at,
                candidates.c.title,
                candidates.c.project,
                candidates.c.provider,
                candidates.c.started_at,
                candidates.c.open_now,
            ).where(candidates.c.device_id.isnot(None), candidates.c.device_id != "")
        )
    # Current work first, then transcript recency. Every open session (including
    # Console sessions not yet marked Done) must never be paged out of the first
    # window. Nothing here may rank on when the reducer last wrote a head: that
    # clock moves while the session does not, which is what made the page rotate
    # under a watcher. Clients keep doing their own visual sort.
    # The total rides on the page query as a window over the whole candidate
    # set. Counting separately evaluated every candidate's correlated
    # predicates a second time: half the statement's cost on a real catalog.
    # An empty page (offset past the end) still counts.
    return _TimelineStatements(
        page=select(candidates.c.session_id, func.count().over().label("total"))
        .order_by(
            candidates.c.open_now.desc(),
            candidates.c.order_at.desc(),
            candidates.c.session_id.desc(),
        )
        .limit(v.limit)
        .offset(v.offset),
        count=select(func.count()).select_from(candidates),
    )


_bound_statement_lock = threading.Lock()


@functools.lru_cache(maxsize=128)
def _bound_timeline_statements(shape: _TimelineShape) -> tuple[Any, _TimelineStatements]:
    """One possibly-open statement and one candidate statement set per shape, all values bound."""

    with _bound_statement_lock:
        possibly_open = _timeline_possibly_open_statement(shape, _BOUND_TIMELINE_VALUES)
        statements = _timeline_statements(shape, _BOUND_TIMELINE_VALUES)
        # Memoize each cache key now, under the lock, rather than on first use
        # from several reader threads at once.
        for statement in (possibly_open, *statements):
            if statement is not None:
                statement._generate_cache_key()
        return possibly_open, statements


class SessionsMixin:
    def _served_session_projection(self, connection: Connection, session: Any, *, observed_at: datetime) -> Any | None:
        """Project one session's served state from its fact heads.

        `claim_queued_input` and the input router must agree on one answer to
        "is a turn running right now"; both read it here rather than each
        deriving it. Returns `None` when the session has no projectable facts.
        """

        from zerg.provider_contract.managed_provider_contracts import contract_for_provider
        from zerg.services.session_state_contract import SessionHostFacts
        from zerg.services.session_state_contract import SessionTranscriptFacts
        from zerg.services.session_state_facts_projector import project_served_session_state_facts

        session_id = str(session.id)
        session_facts = _assemble_session_facts(
            connection,
            session_ids=[session_id],
            observed_at=observed_at,
            compact=True,
        )
        if not session_facts:
            return None
        fact_commit_seq, heads = read_typed_session_heads(connection, session_id=session_id)
        contract = contract_for_provider(session.provider)
        supported_operations = {
            operation
            for operation in ("send_input", "interrupt", "terminate", "tail_output", "resume")
            if contract is not None and bool(getattr(contract, "can_resume" if operation == "resume" else operation, False))
        }
        return project_served_session_state_facts(
            session_id=session_id,
            commit_seq=fact_commit_seq,
            catalog_facts=session_facts[0],
            heads=heads,
            supported_operations=supported_operations,
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="unknown"),
            host=SessionHostFacts(state="unknown"),
            now=observed_at,
        )

    def read_session_activity(self, *, session_id: str, owner_id: int | None = None) -> dict[str, Any]:
        """Report whether the served projection sees a turn running right now.

        Delivering input uses this: a turn start is not dispatched into a running
        turn, because the provider's mid-turn queue is not durable, and a steer
        is only meaningful against one.
        """

        from zerg.services.live_control_catalog import load_live_control_session
        from zerg.services.session_state_contract import input_activity_state

        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            orm = Session(bind=connection, expire_on_commit=False)
            try:
                if owner_id is not None and not self._session_explicitly_belongs_to_owner(
                    connection,
                    session_id=session_id,
                    owner_id=owner_id,
                ):
                    return {"found": False, "observed_at": observed_at.isoformat(), "activity_state": None}
                session = load_live_control_session(orm, session_id)
                if session is None:
                    return {"found": False, "observed_at": observed_at.isoformat(), "activity_state": None}
                projection = self._served_session_projection(connection, session, observed_at=observed_at)
            finally:
                orm.close()
            return {
                "found": True,
                "observed_at": observed_at.isoformat(),
                "activity_state": None if projection is None else input_activity_state(projection),
            }

    def list_session_provider_facts(self, *, session_id: str, limit: int = 200) -> dict[str, Any]:
        """The newest provider facts for a session, newest first."""
        with _read_snapshot(self.engine) as connection:
            facts = _provider_fact_rows(connection, session_id=session_id, limit=limit)
            return {"facts": facts, "commit_seq": str(_current_commit_seq(connection))}

    def insert_session_provider_facts(
        self,
        *,
        session_id: str,
        source_epoch: str,
        provider_facts: tuple[dict[str, Any], ...],
    ) -> dict[str, Any]:
        """Facts for bytes the catalog already holds: replay or backfill. Idempotent."""
        timer = _StageTimer("insert_session_provider_facts")
        with _write_transaction(self.engine, timer=timer) as connection:
            now = datetime.now(UTC)
            inserted = _insert_provider_facts(
                connection,
                session_id=session_id,
                source_epoch=source_epoch,
                provider_facts=provider_facts,
                commit_seq=int(_current_commit_seq(connection)),
                now=now,
            )
            reconciled = _reconcile_delegation_from_task_notifications(
                connection,
                session_id=session_id,
                provider_facts=provider_facts,
                commit_seq=None,
                now=now,
            )
            if inserted:
                # Facts decorate rows (turn ends, tool intents, API errors).
                _advance_transcript_revision(connection, session_ids=(session_id,), commit_seq=_advance_commit_seq(connection, now))
            return {
                "inserted": inserted,
                "delegation_reconciled": reconciled,
                "commit_seq": str(_current_commit_seq(connection)),
            }

    def list_session_timeline(
        self,
        *,
        project: str | None,
        provider: str | None,
        environment: str | None,
        include_test: bool,
        hide_autonomous: bool,
        include_automation: bool,
        include_hidden: bool = False,
        device_id: str | None,
        days_back: int | None,
        limit: int,
        offset: int,
        owner_id: int | None = None,
        include_state_heads: bool = False,
        title_query: str | None = None,
        machine_activity: bool = False,
        utc_offset_minutes: int = 0,
        session_ids: list[str] | None = None,
    ) -> dict[str, Any]:
        """Return one bounded timeline page and all raw facts in one snapshot.

        ``session_ids`` asks the same admission question for only those
        sessions: the rows that still belong on this timeline, with no page
        cut. The live stream uses it to refresh the sessions a write touched
        without re-reading the whole page, and without a second copy of the
        admission rules. ``total`` then counts only those rows.

        ``machine_activity`` reuses this exact candidate set (same ownership,
        visibility and current-work admission) to return per-machine activity
        aggregates instead of a page: sessions started per local day and
        provider, top projects, the latest session, and the counts of open
        and unread candidates. The open count is the SQL superset; callers
        project the served working set before claiming a session is live.
        """

        observed_at = datetime.now(UTC)
        since = observed_at - timedelta(days=days_back) if days_back is not None else None
        machine_window_start: datetime | None = None
        if machine_activity:
            if days_back is None or owner_id is None:
                raise ValueError("machine activity requires days_back and owner_id")
            utc_offset = timedelta(minutes=utc_offset_minutes)
            local_first_day = (observed_at + utc_offset).date() - timedelta(days=days_back - 1)
            machine_window_start = datetime.combine(local_first_day, datetime.min.time(), tzinfo=UTC) - utc_offset
            since = machine_window_start
        title_terms = list(dict.fromkeys(re.findall(r"\w+", title_query, flags=re.UNICODE))) if title_query is not None else []
        if title_query is not None and not title_terms:
            return {"matches": []}
        owner_scoped = include_state_heads or title_query is not None or machine_activity
        if owner_scoped and owner_id is None:
            raise ValueError("canonical timeline projection requires owner_id")
        if session_ids is not None:
            limit = max(1, len(session_ids))
            offset = 0
        shape = _TimelineShape(
            mode="title" if title_query is not None else "machine" if machine_activity else "page",
            targeted=session_ids is not None,
            windowed=since is not None,
            include_test=include_test,
            hide_autonomous=hide_autonomous,
            include_automation=include_automation,
            include_hidden=include_hidden,
            project=project is not None,
            provider=provider is not None,
            environment=environment is not None,
            device_id=device_id is not None,
            owner_scoped=owner_scoped,
        )
        values = _TimelineValues(
            observed_at=observed_at,
            console_fresh_after=observed_at - _CONSOLE_TURN_FRESHNESS,
            since=since,
            session_ids=list(session_ids) if session_ids is not None else None,
            possibly_open_ids=None,
            project=project,
            provider=provider,
            environment=environment,
            device_id=device_id,
            owner_text=str(owner_id) if owner_id is not None else None,
            owner_id=owner_id,
            limit=limit,
            offset=offset,
            title_terms=tuple(title_terms),
        )
        bound = _TIMELINE_STATEMENTS_BOUND and shape.mode != "title"
        with _read_snapshot(self.engine) as connection:
            # Current work is admitted by predicate, not by rank: a session the
            # served state calls open must survive the recency window and the
            # page cut no matter how quiet its transcript is. Read once in this
            # snapshot; the open predicate appears four times in the candidate
            # statement.
            if bound:
                possibly_open_statement, statements = _bound_timeline_statements(shape)
                params = values.params()
                possibly_open_ids = [str(value) for value in connection.execute(possibly_open_statement, params).scalars()]
                params["possibly_open_ids"] = possibly_open_ids
            else:
                possibly_open_ids = [str(value) for value in connection.execute(_timeline_possibly_open_statement(shape, values)).scalars()]
                statements = _timeline_statements(shape, values._replace(possibly_open_ids=possibly_open_ids))
                params = {}
            if shape.mode == "title":
                matches = connection.execute(statements.title, params).mappings()
                return {
                    "matches": [
                        {
                            "session_id": str(row["session_id"]),
                            "title": sanitize_timeline_title(row["title"]),
                            "project": row["project"],
                            "provider": row["provider"],
                            "device_id": row["device_id"],
                            "environment": row["environment"],
                            "started_at": _encode_datetime(row["started_at"]),
                            "user_messages": int(row["user_messages"] or 0),
                        }
                        for row in matches
                    ]
                }
            if shape.mode == "machine":
                assert machine_window_start is not None
                activity_rows = connection.execute(statements.machine, params).mappings()
                return {
                    "observed_at": observed_at.isoformat(),
                    "window_start": machine_window_start.isoformat(),
                    "machines": _summarize_machine_activity_rows(
                        activity_rows,
                        window_start=machine_window_start,
                        utc_offset_minutes=utc_offset_minutes,
                    ),
                }

            page = connection.execute(statements.page, params).all()
            session_ids = [str(row.session_id) for row in page]
            if page:
                total = int(page[0].total)
            else:
                total = int(connection.execute(statements.count, params).scalar_one())
            facts = _assemble_session_facts(
                connection,
                session_ids=session_ids,
                observed_at=observed_at,
                compact=True,
            )
            heads_by_session: dict[str, tuple[list[dict[str, Any]], bool]] = {}
            if include_state_heads:
                _head_commit_seq, grouped_heads = read_typed_sessions_heads(
                    connection,
                    session_ids=session_ids,
                )
                heads_by_session = {session_id: (heads, False) for session_id, heads in grouped_heads.items()}
                _attach_delegation_children(
                    connection, facts=facts, heads_by_session={key: value[0] for key, value in heads_by_session.items()}
                )
            has_real_sessions = total == 0 or any((item["catalog"].get("device_id") or "") != "demo-mac" for item in facts)
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "rows": [
                    {
                        "thread_id": item["primary_thread"]["id"] if item["primary_thread"] is not None else None,
                        "facts": item,
                        **(
                            {
                                "heads_truncated": heads_by_session[str(item["catalog"]["session_id"])][1],
                                "heads": [
                                    {
                                        "family": head["family"],
                                        "session_id": head["session_id"],
                                        "subject_key": head["subject_key"],
                                        "source": head["source"],
                                        "source_epoch": head["source_epoch"],
                                        "evidence_hash": head["evidence_hash"],
                                        "value_json": head["value_json"],
                                        "valid_until": (
                                            head["valid_until"].isoformat()
                                            if isinstance(head["valid_until"], datetime)
                                            else head["valid_until"]
                                        ),
                                        "updated_commit_seq": head["updated_commit_seq"],
                                        # What the activity lease anchors to. Omitted, every
                                        # head this path serializes reads as expired.
                                        "received_at": (
                                            head["received_at"].isoformat()
                                            if isinstance(head["received_at"], datetime)
                                            else head["received_at"]
                                        ),
                                    }
                                    for head in heads_by_session[str(item["catalog"]["session_id"])][0]
                                ],
                            }
                            if include_state_heads
                            else {}
                        ),
                    }
                    for item in facts
                ],
                "total": total,
                "has_real_sessions": has_real_sessions,
            }

    def read_session(self, *, session_id: str, owner_id: int | None = None) -> dict[str, Any]:
        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            if owner_id is not None and not self._session_explicitly_belongs_to_owner(
                connection,
                session_id=session_id,
                owner_id=owner_id,
            ):
                return {
                    "commit_seq": str(_current_commit_seq(connection)),
                    "observed_at": observed_at.isoformat(),
                    "found": False,
                    "facts": None,
                }
            facts = _assemble_session_facts(
                connection,
                session_ids=[session_id],
                observed_at=observed_at,
                compact=False,
            )
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "found": bool(facts),
                "facts": facts[0] if facts else None,
            }

    def read_shadow_session_state(self, *, session_id: str, owner_id: int) -> dict[str, Any]:
        """Read a diagnostic-only Phase 3 projection at one catalog snapshot."""

        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            if not self._session_explicitly_belongs_to_owner(
                connection,
                session_id=session_id,
                owner_id=owner_id,
            ):
                return {
                    "commit_seq": str(_current_commit_seq(connection)),
                    "observed_at": observed_at.isoformat(),
                    "found": False,
                    "provider": None,
                    "head_count": 0,
                    "heads_truncated": False,
                    "legacy_facts": None,
                    "heads": [],
                }
            session_facts = _assemble_session_facts(
                connection,
                session_ids=[session_id],
                observed_at=observed_at,
                compact=False,
            )
            if not session_facts:
                return {
                    "commit_seq": str(_current_commit_seq(connection)),
                    "observed_at": observed_at.isoformat(),
                    "found": False,
                    "provider": None,
                    "head_count": 0,
                    "heads_truncated": False,
                    "legacy_facts": None,
                    "heads": [],
                }
            provider = str(session_facts[0]["catalog"].get("provider") or "").strip().lower()
            commit_seq, heads = read_typed_session_heads(
                connection,
                session_id=session_id,
            )
            heads_truncated = False
            _attach_delegation_children(connection, facts=session_facts, heads_by_session={session_id: heads})
            return {
                "commit_seq": str(commit_seq),
                "observed_at": observed_at.isoformat(),
                "found": True,
                "provider": provider or None,
                "head_count": len(heads),
                "heads_truncated": heads_truncated,
                "legacy_facts": session_facts[0],
                "heads": [
                    {
                        "family": head["family"],
                        "session_id": head["session_id"],
                        "subject_key": head["subject_key"],
                        "source": head["source"],
                        "source_epoch": head["source_epoch"],
                        "evidence_hash": head["evidence_hash"],
                        "value_json": head["value_json"],
                        "valid_until": (
                            head["valid_until"].isoformat() if isinstance(head["valid_until"], datetime) else head["valid_until"]
                        ),
                        "updated_commit_seq": head["updated_commit_seq"],
                        # What the activity lease anchors to. Omitted, every
                        # head this path serializes reads as expired.
                        "received_at": (
                            head["received_at"].isoformat() if isinstance(head["received_at"], datetime) else head["received_at"]
                        ),
                    }
                    for head in heads
                ],
            }

    def read_shadow_sessions_state(self, *, session_ids: list[str], owner_id: int) -> dict[str, Any]:
        """Read up to twenty owner-scoped session projections in one snapshot."""

        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            owner_exists = connection.execute(
                select(LiveUser.id).where(LiveUser.id == owner_id, LiveUser.is_active.is_(True))
            ).scalar_one_or_none()
            owned_ids = (
                [
                    session_id
                    for session_id in session_ids
                    if self._resolve_session_owner_id(connection, session_id=session_id) == str(owner_id)
                ]
                if owner_exists is not None
                else []
            )
            facts = _assemble_session_facts(
                connection,
                session_ids=owned_ids,
                observed_at=observed_at,
                compact=False,
            )
            facts_by_id = {
                str(catalog["session_id"]): item
                for item in facts
                if isinstance(item, dict) and isinstance((catalog := item.get("catalog")), dict) and catalog.get("session_id")
            }
            commit_seq, heads_by_session = read_typed_sessions_heads(
                connection,
                session_ids=owned_ids,
            )
            _attach_delegation_children(connection, facts=facts, heads_by_session=heads_by_session)
            sessions = []
            for session_id in session_ids:
                session_facts = facts_by_id.get(session_id)
                heads = heads_by_session.get(session_id, [])
                provider = str(session_facts["catalog"].get("provider") or "").strip().lower() if session_facts is not None else ""
                sessions.append(
                    {
                        "session_id": session_id,
                        "found": session_facts is not None,
                        "provider": provider or None,
                        "head_count": len(heads),
                        "heads_truncated": False,
                        "legacy_facts": session_facts,
                        "heads": [
                            {
                                "family": head["family"],
                                "session_id": head["session_id"],
                                "subject_key": head["subject_key"],
                                "source": head["source"],
                                "source_epoch": head["source_epoch"],
                                "evidence_hash": head["evidence_hash"],
                                "value_json": head["value_json"],
                                "valid_until": (
                                    head["valid_until"].isoformat() if isinstance(head["valid_until"], datetime) else head["valid_until"]
                                ),
                                "updated_commit_seq": head["updated_commit_seq"],
                                # What the activity lease anchors to. Omitted, every
                                # head this path serializes reads as expired.
                                "received_at": (
                                    head["received_at"].isoformat() if isinstance(head["received_at"], datetime) else head["received_at"]
                                ),
                            }
                            for head in heads
                        ],
                    }
                )
            return {
                "commit_seq": str(commit_seq),
                "observed_at": observed_at.isoformat(),
                "sessions": sessions,
            }

    def read_sessions(self, *, session_ids: list[str], owner_id: int | None = None) -> dict[str, Any]:
        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            if owner_id is not None:
                session_ids = [
                    session_id
                    for session_id in session_ids
                    if self._session_explicitly_belongs_to_owner(
                        connection,
                        session_id=session_id,
                        owner_id=owner_id,
                    )
                ]
            facts = _assemble_session_facts(
                connection,
                session_ids=session_ids,
                observed_at=observed_at,
                compact=False,
            )
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "facts": facts,
            }

    def read_shadow_session_state_health(self, *, owner_id: int) -> dict[str, Any]:
        """Summarize bounded reducer storage and recent heartbeat outcomes."""

        observed_at = datetime.now(UTC)
        with _read_snapshot(self.engine) as connection:
            canonical_owners = connection.execute(
                select(LiveUser.id, LiveUser.is_active)
                .where(or_(LiveUser.provider != "service", LiveUser.provider.is_(None)))
                .order_by(LiveUser.id.asc())
                .limit(2)
            ).all()
            if len(canonical_owners) != 1 or int(canonical_owners[0].id) != owner_id or canonical_owners[0].is_active is not True:
                return {
                    "found": False,
                    "commit_seq": str(_current_commit_seq(connection)),
                    "observed_at": observed_at.isoformat(),
                }

            device_ids = tuple(
                str(value)
                for value in connection.execute(
                    select(LiveDeviceToken.device_id)
                    .where(LiveDeviceToken.owner_id == owner_id, LiveDeviceToken.revoked_at.is_(None))
                    .distinct()
                    .order_by(LiveDeviceToken.device_id.asc())
                    .limit(MACHINE_ENROLLMENT_LIMIT)
                ).scalars()
            )

            owner_text = str(owner_id)
            live_sessions = LiveSession.__table__
            storage_sessions = StorageSession.__table__
            state_table = LiveSessionState.__table__
            resume_table = LiveResumeContract.__table__
            conn_table = LiveSessionConnection.__table__
            run_table = LiveSessionRun.__table__
            thread_table = LiveSessionThread.__table__
            owner_predicate = or_(live_sessions.c.owner_id == owner_text, storage_sessions.c.owner_id == owner_text)

            state_scope = state_table.outerjoin(
                live_sessions,
                live_sessions.c.session_id == state_table.c.session_id,
            ).outerjoin(
                storage_sessions,
                storage_sessions.c.session_id == state_table.c.session_id,
            )
            state_counts_row = connection.execute(
                select(
                    func.sum(case((state_table.c.activity_observed_at.is_not(None), 1), else_=0)),
                    func.sum(case((state_table.c.delegation_sources_json.is_not(None), 1), else_=0)),
                    func.sum(case((state_table.c.runtime_meta_json.is_not(None), 1), else_=0)),
                )
                .select_from(state_scope)
                .where(owner_predicate)
            ).one()
            resume_scope = resume_table.outerjoin(
                live_sessions,
                live_sessions.c.session_id == resume_table.c.session_id,
            ).outerjoin(
                storage_sessions,
                storage_sessions.c.session_id == resume_table.c.session_id,
            )
            continuation_count = int(
                connection.execute(select(func.count()).select_from(resume_scope).where(owner_predicate)).scalar_one() or 0
            )
            control_scope = (
                conn_table.join(run_table, run_table.c.id == conn_table.c.run_id)
                .join(thread_table, thread_table.c.id == run_table.c.thread_id)
                .outerjoin(live_sessions, live_sessions.c.session_id == thread_table.c.session_id)
                .outerjoin(storage_sessions, storage_sessions.c.session_id == thread_table.c.session_id)
            )
            control_count = int(
                connection.execute(
                    select(func.count())
                    .select_from(control_scope)
                    .where(
                        owner_predicate,
                        conn_table.c.released_at.is_(None),
                        conn_table.c.control_observed_at.is_not(None),
                    )
                ).scalar_one()
                or 0
            )
            head_counts = {
                family: count
                for family, count in (
                    ("activity", int(state_counts_row[0] or 0)),
                    ("continuation", continuation_count),
                    ("control", control_count),
                    ("delegation", int(state_counts_row[1] or 0)),
                    ("runtime_meta", int(state_counts_row[2] or 0)),
                )
                if count > 0
            }
            receipt_count = 0
            conflict_count = 0
            parity_delta_count = 0
            recent_rows = (
                connection.execute(
                    select(LiveHeartbeatStamp.received_at, LiveHeartbeatStamp.catalog_result_json)
                    .where(
                        LiveHeartbeatStamp.device_id.in_(device_ids),
                        LiveHeartbeatStamp.received_at >= observed_at - SHADOW_STATE_HEALTH_WINDOW,
                        LiveHeartbeatStamp.catalog_result_json.is_not(None),
                    )
                    .order_by(LiveHeartbeatStamp.received_at.desc())
                    .limit(SHADOW_STATE_HEALTH_SAMPLE_LIMIT + 1)
                ).all()
                if device_ids
                else []
            )
            recent_truncated = len(recent_rows) > SHADOW_STATE_HEALTH_SAMPLE_LIMIT
            recent_rows = recent_rows[:SHADOW_STATE_HEALTH_SAMPLE_LIMIT]

            reducer_status_counts: dict[str, int] = {}
            parity_status_counts: dict[str, int] = {}
            totals = {
                "changed_heads": 0,
                "duplicates": 0,
                "stale": 0,
                "conflicts": 0,
                "parity_deltas": 0,
                "parity_missing_heads": 0,
            }
            identity_binding_totals = {
                "bound": 0,
                "matched": 0,
                "unbound": 0,
                "mismatched": 0,
            }
            malformed_results = 0
            for row in recent_rows:
                try:
                    result = _decode_json_object(row.catalog_result_json)
                    reducer = result.get("shadow_reducer")
                    parity = result.get("shadow_parity")
                    if not isinstance(reducer, dict) or not isinstance(parity, dict):
                        raise ValueError("shadow outcome is missing")
                    reducer_status = reducer.get("status")
                    parity_status = parity.get("status")
                    if reducer_status not in {
                        "disabled",
                        "no_evidence",
                        "unsupported_schema",
                        "oversize_evidence",
                        "applied",
                        "failed",
                    }:
                        raise ValueError("unknown shadow reducer status")
                    if parity_status not in {
                        "disabled",
                        "legacy_unavailable",
                        "no_evidence",
                        "unsupported_schema",
                        "oversize_evidence",
                        "compared",
                        "failed",
                    }:
                        raise ValueError("unknown shadow parity status")
                    reducer_counters = {
                        field: _non_negative_int(reducer.get(field, 0), field)
                        for field in ("changed_heads", "duplicates", "stale", "conflicts")
                    }
                    parity_counters = {
                        "parity_deltas": _non_negative_int(parity.get("deltas", 0), "deltas"),
                        "parity_missing_heads": _non_negative_int(
                            parity.get("missing_heads", 0),
                            "missing_heads",
                        ),
                    }
                    identity_binding = reducer.get("identity_binding")
                    if identity_binding is not None:
                        if not isinstance(identity_binding, dict):
                            raise ValueError("shadow identity binding outcome is invalid")
                        for field in identity_binding_totals:
                            identity_binding_totals[field] += _non_negative_int(
                                identity_binding.get(field, 0),
                                f"identity_binding.{field}",
                            )
                    reducer_status_counts[reducer_status] = reducer_status_counts.get(reducer_status, 0) + 1
                    parity_status_counts[parity_status] = parity_status_counts.get(parity_status, 0) + 1
                    for field, value in {**reducer_counters, **parity_counters}.items():
                        totals[field] += value
                except (RuntimeError, TypeError, ValueError):
                    malformed_results += 1

            return {
                "found": True,
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "ingest_enabled": True,
                "parity_enabled": False,
                "storage": {
                    "head_counts": head_counts,
                    "head_capacity_per_family": MAX_HEADS_PER_FAMILY,
                    "receipt_count": receipt_count,
                    "conflict_count": conflict_count,
                    "parity_delta_count": parity_delta_count,
                },
                "recent_batches": {
                    "sample_size": len(recent_rows),
                    "sample_limit": SHADOW_STATE_HEALTH_SAMPLE_LIMIT,
                    "window_seconds": int(SHADOW_STATE_HEALTH_WINDOW.total_seconds()),
                    "truncated": recent_truncated,
                    "newest_received_at": _encode_datetime(recent_rows[0].received_at) if recent_rows else None,
                    "oldest_received_at": _encode_datetime(recent_rows[-1].received_at) if recent_rows else None,
                    "malformed_results": malformed_results,
                    "reducer_status_counts": reducer_status_counts,
                    "parity_status_counts": parity_status_counts,
                    "identity_binding": identity_binding_totals,
                    **totals,
                },
            }

    def list_active_session_ids(self, *, limit: int, days_back: int, observed_at: datetime) -> dict[str, Any]:
        """Return bounded recently observed session identities from the live lane."""

        with _read_snapshot(self.engine) as connection:
            return {
                "session_ids": _active_session_ids(connection, limit=limit, days_back=days_back, observed_at=observed_at),
                "commit_seq": str(_current_commit_seq(connection)),
            }

    def read_cutover_consistency(self, *, observed_at: datetime) -> dict[str, Any]:
        """Answer a deployment's read-consistency probe from one read snapshot.

        The probe used to make four calls spread over three read lanes: the
        active list on the two-worker interactive lane, which reconnecting
        desktops' timeline replays fill at exactly that moment, and the queued
        list on the unbounded projector lane, behind background work. The same
        queries now run once, here, on the control lane.
        """

        from zerg.services.live_session_inputs import list_session_ids_with_queued_live_receipts

        with _read_snapshot(self.engine) as connection:
            active_ids = _active_session_ids(connection, limit=1, days_back=1, observed_at=observed_at)
            orm = Session(bind=connection, expire_on_commit=False)
            try:
                queued_ids = list_session_ids_with_queued_live_receipts(orm, limit=1)
            finally:
                orm.close()
            meta = connection.execute(
                select(catalog_meta.c.catalog_id, catalog_meta.c.schema_version, catalog_meta.c.commit_seq).where(
                    catalog_meta.c.singleton == 1
                )
            ).one()
            probe_session = _served_read_probe_session(connection)
        return {
            "catalog_id": str(meta.catalog_id),
            "schema_version": meta.schema_version,
            "commit_seq": str(meta.commit_seq),
            "active_session_ids": active_ids,
            "queued_session_ids": [str(session_id) for session_id in queued_ids],
            "probe_session": probe_session,
        }

    def reclassify_session_origin(
        self,
        *,
        session_id: str,
        origin_kind: str,
        observed_at: datetime,
        subagent_parent_session_id: str | None = None,
        subagent_run_id: str | None = None,
    ) -> dict[str, Any]:
        """Reclassify a session's hidden origin across the hot and durable stores.

        Operational backfill for already-archived automation rows: flips
        ``origin_kind`` + ``hidden_from_default_timeline`` on the live catalog,
        timeline card, thread rows, and the durable storage session in one write
        transaction. When ``subagent_parent_session_id`` is provided (e.g. from
        a Hatch run manifest's ``provenance.caller_session_id``), binds the
        child's parent lineage if not already set.
        """
        normalized = str(origin_kind or "").strip().lower().replace("-", "_")
        if normalized not in ("hatch_automation", "test_or_canary"):
            return {"invalid_origin_kind": True}
        try:
            session_key = str(UUID(str(session_id)))
        except ValueError:
            session_key = str(session_id).strip()
        parent_key = str(subagent_parent_session_id).strip() if subagent_parent_session_id else None
        if parent_key:
            try:
                parent_key = str(UUID(parent_key))
            except ValueError:
                parent_key = None
        if parent_key == session_key:
            parent_key = None
        run_key = str(subagent_run_id).strip() if subagent_run_id and str(subagent_run_id).strip() else None
        expected_surface = "hatch" if normalized == "hatch_automation" else "test"
        storage_table = StorageSession.__table__
        with _write_transaction(self.engine) as connection:
            storage_current = (
                connection.execute(
                    select(
                        storage_table.c.owner_id,
                        storage_table.c.origin_kind,
                        storage_table.c.hidden_from_default_timeline,
                        storage_table.c.launch_actor,
                        storage_table.c.launch_surface,
                        storage_table.c.subagent_parent_session_id,
                        storage_table.c.subagent_run_id,
                        storage_table.c.is_subagent,
                    ).where(storage_table.c.session_id == session_key)
                )
                .mappings()
                .first()
            )
            parent_conflict = False
            effective_parent = None
            effective_run = None
            if storage_current is not None:
                existing_parent = str(storage_current["subagent_parent_session_id"] or "").strip() or None
                existing_run = str(storage_current["subagent_run_id"] or "").strip() or None
                if parent_key:
                    if existing_parent is not None and existing_parent != parent_key:
                        parent_conflict = True
                    elif existing_parent is None:
                        parent_row = connection.execute(
                            select(storage_table.c.owner_id).where(storage_table.c.session_id == parent_key)
                        ).first()
                        if parent_row is not None and str(parent_row[0]) == str(storage_current["owner_id"]):
                            effective_parent = parent_key
                if run_key and existing_run is None and not parent_conflict:
                    effective_run = run_key
                already_converged = (
                    storage_current["origin_kind"] == normalized
                    and int(storage_current["hidden_from_default_timeline"] or 0) == 1
                    and storage_current["launch_actor"] == "automation"
                    and storage_current["launch_surface"] == expected_surface
                    and effective_parent is None
                    and effective_run is None
                )
                if already_converged:
                    return {
                        "reclassified": True,
                        "changed": False,
                        "conflict": parent_conflict,
                        "rows_changed": 0,
                        "commit_seq": str(_current_commit_seq(connection)),
                    }

            changed_rows = 0
            commit_seq = _advance_commit_seq(connection, observed_at)
            for table in (LiveSessionCatalog.__table__, LiveTimelineCard.__table__, storage_table):
                values: dict[str, Any] = {
                    "origin_kind": normalized,
                    "hidden_from_default_timeline": 1,
                    "launch_actor": "automation",
                    "launch_surface": expected_surface,
                    "updated_at": observed_at,
                }
                if table is storage_table:
                    values["commit_seq"] = commit_seq
                    if effective_parent:
                        values["subagent_parent_session_id"] = effective_parent
                        values["is_subagent"] = 1
                    if effective_run:
                        values["subagent_run_id"] = effective_run
                result = connection.execute(update(table).where(table.c.session_id == session_key).values(**values))
                changed_rows += int(result.rowcount or 0)
            thread_result = connection.execute(
                update(LiveSessionThread.__table__)
                .where(LiveSessionThread.__table__.c.session_id == session_key)
                .values(
                    origin_kind=normalized,
                    hidden_from_default_timeline=1,
                    updated_at=observed_at,
                )
            )
            changed_rows += int(thread_result.rowcount or 0)
        return {
            "reclassified": changed_rows > 0,
            "changed": changed_rows > 0,
            "conflict": parent_conflict,
            "rows_changed": changed_rows,
            "commit_seq": str(commit_seq),
        }

    def reconcile_session_visibility(
        self,
        *,
        session_id: str,
        system_hidden: bool,
        observed_at: datetime,
    ) -> dict[str, Any]:
        """Converge the denormalized system flag without rewriting raw facts."""

        session_key = str(session_id)
        with _write_transaction(self.engine) as connection:
            storage_row = (
                connection.execute(
                    select(StorageSession.__table__.c.raw_state, StorageSession.__table__.c.render_state).where(
                        StorageSession.__table__.c.session_id == session_key
                    )
                )
                .mappings()
                .first()
            )
            retired = bool(storage_row and (storage_row["raw_state"] == "retired" or storage_row["render_state"] == "retired"))
            effective_system_hidden = bool(system_hidden or retired)
            target = int(effective_system_hidden)
            changed_rows = 0
            found = False
            for table in (LiveSessionCatalog.__table__, LiveTimelineCard.__table__, StorageSession.__table__):
                present = connection.execute(select(table.c.session_id).where(table.c.session_id == session_key)).first()
                found = found or present is not None
                result = connection.execute(
                    update(table)
                    .where(
                        table.c.session_id == session_key,
                        table.c.hidden_from_default_timeline != target,
                    )
                    .values(hidden_from_default_timeline=target, updated_at=observed_at)
                )
                changed_rows += int(result.rowcount or 0)
            result = connection.execute(
                update(LiveSessionThread.__table__)
                .where(
                    LiveSessionThread.__table__.c.session_id == session_key,
                    LiveSessionThread.__table__.c.hidden_from_default_timeline != target,
                )
                .values(hidden_from_default_timeline=target, updated_at=observed_at)
            )
            changed_rows += int(result.rowcount or 0)
            commit_seq = _advance_commit_seq(connection, observed_at) if changed_rows else _current_commit_seq(connection)
            if changed_rows:
                connection.execute(
                    update(StorageSession.__table__)
                    .where(StorageSession.__table__.c.session_id == session_key)
                    .values(commit_seq=commit_seq)
                )
        return {
            "found": found,
            "reconciled": found,
            "rows_changed": changed_rows,
            "system_hidden": effective_system_hidden,
            "commit_seq": str(commit_seq),
        }

    def reconcile_all_session_visibility(
        self,
        *,
        apply: bool,
        observed_at: datetime,
    ) -> dict[str, Any]:
        """Evaluate the complete catalog/storage union and converge mirrors."""

        catalog_table = LiveSessionCatalog.__table__
        card_table = LiveTimelineCard.__table__
        storage_table = StorageSession.__table__
        thread_table = LiveSessionThread.__table__
        context = _write_transaction(self.engine) if apply else _read_snapshot(self.engine)
        with context as connection:
            catalogs = {str(row["session_id"]): row for row in connection.execute(select(catalog_table)).mappings()}
            cards = {str(row["session_id"]): row for row in connection.execute(select(card_table)).mappings()}
            storage = {str(row["session_id"]): row for row in connection.execute(select(storage_table)).mappings()}
            primary_threads = {
                str(row["session_id"]): row
                for row in connection.execute(select(thread_table).where(thread_table.c.is_primary == 1)).mappings()
            }
            session_ids = sorted(set(catalogs) | set(cards) | set(storage) | set(primary_threads))
            actionable: list[str] = []
            targets: dict[str, int] = {}
            unresolved: list[str] = []
            reason_counts: dict[str, int] = {}
            mirror_rows: list[dict[str, Any]] = []
            for session_id in session_ids:
                catalog_present = session_id in catalogs
                storage_present = session_id in storage
                catalog_row = catalogs.get(session_id) or {}
                storage_row = storage.get(session_id) or {}
                card_row = cards.get(session_id) or {}
                thread_row = primary_threads.get(session_id) or {}

                # Provenance has one authority per generation.  A missing
                # value on the authoritative row is unknown; it must not be
                # replaced by a stale denormalized mirror that can keep a
                # repaired human session classified as automation forever.
                provenance = catalog_row if catalog_present else storage_row if storage_present else card_row
                content = storage_row if storage_present else catalog_row if catalog_present else card_row
                decision = evaluate_origin_visibility(
                    SessionVisibilityFacts(
                        provider=provenance.get("provider"),
                        project=provenance.get("project"),
                        environment=provenance.get("environment"),
                        origin_kind=provenance.get("origin_kind"),
                        launch_actor=provenance.get("launch_actor"),
                        launch_surface=provenance.get("launch_surface"),
                        cwd=content.get("cwd"),
                        machine_id=content.get("machine_id") or provenance.get("device_id"),
                        primary_thread_is_worker_only=thread_row.get("branch_kind") == "subagent",
                        # Storage-v2 sessions have no live thread row, so the
                        # sweep must read the same worker evidence ingest stored.
                        # Without this it would revisit every hidden subagent and
                        # helpfully reveal it again.
                        is_subagent=bool(storage_row.get("is_subagent")) if storage_row else False,
                    )
                )
                retired = bool(storage_row and (storage_row.get("raw_state") == "retired" or storage_row.get("render_state") == "retired"))
                system_hidden = bool(decision.system_hidden or retired)
                for reason in decision.reason_keys:
                    reason_counts[reason] = reason_counts.get(reason, 0) + 1
                if retired:
                    reason_counts["retired_source"] = reason_counts.get("retired_source", 0) + 1
                current_values = [
                    bool(row.get("hidden_from_default_timeline")) for row in (catalog_row, card_row, storage_row, thread_row) if row
                ]
                if any(value != system_hidden for value in current_values):
                    actionable.append(session_id)
                    targets[session_id] = int(system_hidden)
                final_hidden = system_hidden
                preferences = catalog_row if catalog_present else storage_row if storage_present else card_row
                user_hidden = bool(preferences.get("user_hidden_from_timeline"))
                # A reveal is just as important as a hide.  Include every
                # changed row so search/worklog projections can clear stale
                # flags; non-default rows are included for idempotent repair.
                if session_id in targets or final_hidden or user_hidden:
                    mirror_rows.append(
                        {
                            "session_id": session_id,
                            "system_hidden": final_hidden,
                            "test_scope_visible": visible_in_test_scope(decision),
                            "user_hidden_from_timeline": user_hidden,
                        }
                    )

            changed_rows = 0
            commit_seq = _current_commit_seq(connection)
            if apply and actionable:
                commit_seq = _advance_commit_seq(connection, observed_at)
                for target in (0, 1):
                    target_ids = [session_id for session_id, value in targets.items() if value == target]
                    if not target_ids:
                        continue
                    for table in (catalog_table, card_table, storage_table):
                        values: dict[str, Any] = {
                            "hidden_from_default_timeline": target,
                            "updated_at": observed_at,
                        }
                        if table is storage_table:
                            values["commit_seq"] = commit_seq
                        result = connection.execute(
                            update(table)
                            .where(
                                table.c.session_id.in_(target_ids),
                                func.coalesce(table.c.hidden_from_default_timeline, 0) != target,
                            )
                            .values(**values)
                        )
                        changed_rows += int(result.rowcount or 0)
                    result = connection.execute(
                        update(thread_table)
                        .where(
                            thread_table.c.session_id.in_(target_ids),
                            thread_table.c.is_primary == 1,
                            func.coalesce(thread_table.c.hidden_from_default_timeline, 0) != target,
                        )
                        .values(hidden_from_default_timeline=target, updated_at=observed_at)
                    )
                    changed_rows += int(result.rowcount or 0)

            return {
                "mode": "apply" if apply else "dry_run",
                "evaluated": len(session_ids),
                "actionable_count": len(actionable),
                "actionable_session_ids": actionable,
                "proven_hidden_count": sum(1 for row in mirror_rows if row["system_hidden"]),
                "derived_visibility_count": len(mirror_rows),
                "unresolved_hidden_count": len(unresolved),
                "unresolved_hidden_session_ids": unresolved,
                "reason_counts": reason_counts,
                "changed_rows": changed_rows,
                "mirror_rows": mirror_rows if apply else [],
                "commit_seq": str(commit_seq),
            }

    def update_session_preferences(
        self,
        *,
        session_id: str,
        owner_id: int,
        done: bool | None = None,
        done_through: datetime | None = None,
        notification_muted: bool | None = None,
        user_hidden_from_timeline: bool | None = None,
        observed_at: datetime,
        last_read_at: datetime | None = None,
        last_user_input_at: datetime | None = None,
    ) -> dict[str, Any]:
        """Update bounded user-owned session state in one catalog transaction.

        Scoped like every other owner-bound write: a session that does not
        explicitly belong to ``owner_id`` reports ``found: False``, which is the
        same answer an unknown session id gets, so the caller cannot use this
        route as an existence oracle.
        """

        table = LiveSessionCatalog.__table__
        with _write_transaction(self.engine) as connection:
            if not self._session_explicitly_belongs_to_owner(connection, session_id=session_id, owner_id=owner_id):
                return {
                    "found": False,
                    "preferences": None,
                    "commit_seq": str(_current_commit_seq(connection)),
                }
            current = (
                connection.execute(
                    select(
                        table.c.notification_muted,
                        table.c.user_hidden_from_timeline,
                        table.c.user_hidden_at,
                        table.c.last_console_result_at,
                        table.c.last_read_at,
                        table.c.done_at,
                        table.c.last_user_input_at,
                    ).where(table.c.session_id == session_id)
                )
                .mappings()
                .first()
            )
            if current is None:
                storage_current = (
                    connection.execute(
                        select(
                            StorageSession.__table__.c.notification_muted,
                            StorageSession.__table__.c.user_hidden_from_timeline,
                            StorageSession.__table__.c.last_user_input_at,
                        ).where(StorageSession.__table__.c.session_id == session_id)
                    )
                    .mappings()
                    .first()
                )
                if storage_current is not None:
                    storage_values: dict[str, Any] = {"updated_at": observed_at}
                    if notification_muted is not None:
                        storage_values["notification_muted"] = int(notification_muted)
                    if user_hidden_from_timeline is not None:
                        storage_values["user_hidden_from_timeline"] = int(user_hidden_from_timeline)
                        storage_values["user_hidden_at"] = observed_at if user_hidden_from_timeline else None
                    storage_input_at = _as_aware_utc(storage_current["last_user_input_at"])
                    if last_user_input_at is not None and (storage_input_at is None or last_user_input_at > storage_input_at):
                        storage_values["last_user_input_at"] = last_user_input_at
                    changed = set(storage_values) != {"updated_at"}
                    if changed:
                        connection.execute(
                            update(StorageSession.__table__)
                            .where(StorageSession.__table__.c.session_id == session_id)
                            .values(**storage_values)
                        )
                    commit_seq = _advance_commit_seq(connection, observed_at) if changed else _current_commit_seq(connection)
                    return {
                        "found": True,
                        "preferences": {
                            "notification_muted": bool(storage_values.get("notification_muted", storage_current["notification_muted"])),
                            "user_hidden_from_timeline": (
                                user_hidden_from_timeline
                                if user_hidden_from_timeline is not None
                                else bool(storage_current["user_hidden_from_timeline"])
                            ),
                            "last_read_at": None,
                            "done_at": None,
                            "last_user_input_at": _encode_datetime(storage_values.get("last_user_input_at") or storage_input_at),
                        },
                        "updated": changed,
                        "commit_seq": str(commit_seq),
                    }
                return {
                    "found": False,
                    "preferences": None,
                    "commit_seq": str(_current_commit_seq(connection)),
                }

            current_result_at = _as_aware_utc(current["last_console_result_at"])
            if last_read_at is not None and current_result_at is not None and last_read_at > current_result_at:
                return {
                    "found": True,
                    "read_through_rejected": True,
                    "preferences": None,
                    "commit_seq": str(_current_commit_seq(connection)),
                }

            values: dict[str, Any] = {}
            if notification_muted is not None and notification_muted != bool(current["notification_muted"]):
                values["notification_muted"] = int(notification_muted)
            if user_hidden_from_timeline is not None and user_hidden_from_timeline != bool(current["user_hidden_from_timeline"]):
                values["user_hidden_from_timeline"] = int(user_hidden_from_timeline)
                values["user_hidden_at"] = observed_at if user_hidden_from_timeline else None

            current_read_at = _as_aware_utc(current["last_read_at"])
            current_done_at = _as_aware_utc(current["done_at"])
            effective_read_at = current_read_at
            effective_done_at = current_done_at

            if last_read_at is not None and (effective_read_at is None or last_read_at > effective_read_at):
                values["last_read_at"] = last_read_at
                effective_read_at = last_read_at

            if done is True:
                # Done is bounded to what the client observed when `done_through`
                # is provided so a newer Console result that landed milliseconds
                # earlier stays Open and Unread.
                target_done_at = (
                    done_through
                    if done_through is not None
                    else (max(observed_at, current_result_at) if current_result_at is not None else observed_at)
                )
                if effective_done_at is None or target_done_at > effective_done_at:
                    values["done_at"] = target_done_at
                    effective_done_at = target_done_at
                # Marking Done also acknowledges unread through what was seen.
                ack_through = done_through if done_through is not None else current_result_at
                if ack_through is not None and (effective_read_at is None or ack_through > effective_read_at):
                    values["last_read_at"] = ack_through
                    effective_read_at = ack_through
            elif done is False:
                if current_done_at is not None:
                    values["done_at"] = None
                    effective_done_at = None

            # Max-write for the owner's last composer input.
            current_input_at = _as_aware_utc(current["last_user_input_at"])
            if last_user_input_at is not None and (current_input_at is None or last_user_input_at > current_input_at):
                values["last_user_input_at"] = last_user_input_at
            if values:
                values["updated_at"] = observed_at
                connection.execute(update(table).where(table.c.session_id == session_id).values(**values))
            # Reconcile durable storage preferences (StorageSession carries
            # notification_muted, user_hidden_from_timeline, user_hidden_at, last_user_input_at).
            storage_values = {
                key: values.get(key, current[key]) for key in ("notification_muted", "user_hidden_from_timeline", "user_hidden_at")
            }
            storage_table = StorageSession.__table__
            storage_changed = connection.execute(
                update(storage_table)
                .where(
                    storage_table.c.session_id == session_id,
                    or_(*(storage_table.c[key].is_distinct_from(value) for key, value in storage_values.items())),
                )
                .values(**storage_values, updated_at=observed_at)
            ).rowcount
            if last_user_input_at is not None:
                storage_changed += connection.execute(
                    update(storage_table)
                    .where(
                        storage_table.c.session_id == session_id,
                        or_(storage_table.c.last_user_input_at.is_(None), storage_table.c.last_user_input_at < last_user_input_at),
                    )
                    .values(last_user_input_at=last_user_input_at, updated_at=observed_at)
                ).rowcount
            card_table = LiveTimelineCard.__table__
            card_values = {key: storage_values[key] for key in ("user_hidden_from_timeline", "user_hidden_at")}
            card_changed = connection.execute(
                update(card_table)
                .where(
                    card_table.c.session_id == session_id,
                    or_(*(card_table.c[key].is_distinct_from(value) for key, value in card_values.items())),
                )
                .values(**card_values, updated_at=observed_at)
            ).rowcount
            changed = bool(values) or bool(storage_changed) or bool(card_changed)
            commit_seq = _advance_commit_seq(connection, observed_at) if changed else _current_commit_seq(connection)
            return {
                "found": True,
                "preferences": {
                    "notification_muted": (notification_muted if notification_muted is not None else bool(current["notification_muted"])),
                    "user_hidden_from_timeline": (
                        user_hidden_from_timeline if user_hidden_from_timeline is not None else bool(current["user_hidden_from_timeline"])
                    ),
                    "last_read_at": _encode_datetime(effective_read_at),
                    "done_at": _encode_datetime(effective_done_at),
                    "last_user_input_at": _encode_datetime(values.get("last_user_input_at") or current_input_at),
                },
                "updated": changed,
                "commit_seq": str(commit_seq),
            }

    def resolve_session_prefix(self, *, prefix: str, owner_id: int) -> dict[str, Any]:
        observed_at = datetime.now(UTC)
        catalog = LiveSessionCatalog.__table__
        live = LiveSession.__table__
        storage = StorageSession.__table__
        user = LiveUser.__table__
        with _read_snapshot(self.engine) as connection:
            matches = list(
                connection.execute(
                    select(
                        catalog.c.session_id,
                        catalog.c.provider,
                        catalog.c.device_name,
                        catalog.c.started_at,
                        catalog.c.ended_at,
                    )
                    .where(
                        catalog.c.session_id.like(f"{prefix}%"),
                        or_(
                            select(live.c.session_id)
                            .where(live.c.session_id == catalog.c.session_id, live.c.owner_id == str(owner_id))
                            .exists(),
                            select(storage.c.session_id)
                            .where(storage.c.session_id == catalog.c.session_id, storage.c.owner_id == str(owner_id))
                            .exists(),
                        ),
                    )
                    .order_by(catalog.c.session_id.asc())
                    .limit(2)
                ).mappings()
            )
            status = "unique" if len(matches) == 1 else "ambiguous" if len(matches) > 1 else "missing"
            session_preview: dict[str, Any] | None = None
            owner_preview: dict[str, str | None] | None = None
            if status == "unique":
                match = matches[0]
                session_preview = {
                    "session_id": str(match["session_id"]),
                    "provider": str(match["provider"]),
                    "device_name": match["device_name"],
                    "started_at": _encode_datetime(match["started_at"]),
                    "ended_at": _encode_datetime(match["ended_at"]),
                }
                owner_ref = self._resolve_session_owner_id(connection, session_id=str(match["session_id"]))
                owner_row = (
                    connection.execute(select(user.c.display_name, user.c.email).where(user.c.id == owner_ref)).mappings().first()
                    if owner_ref is not None
                    else None
                )
                if owner_row is not None:
                    display_name = str(owner_row["display_name"] or "").strip() or None
                    email = str(owner_row["email"] or "").strip()
                    email_local = email.split("@", 1)[0] or None if "@" in email else None
                    owner_preview = {"display_name": display_name, "email_local": email_local}
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "status": status,
                "session_id": session_preview["session_id"] if session_preview is not None else None,
                "session": session_preview,
                "owner": owner_preview,
            }

    @staticmethod
    def _iso_or_none(value) -> str | None:
        aware = _as_aware_utc(value)
        return aware.isoformat() if aware is not None else None

    def list_session_subagents(self, *, session_id: str, owner_id: str, limit: int = 200) -> dict[str, Any]:
        """List bounded child transcripts plus source-authored references.

        Historical spawn observations are evidence only. They do not make a
        child live or pending, and unresolved references remain visible without
        inventing a Longhouse session id.
        """

        session_table = StorageSession.__table__
        with _read_snapshot(self.engine) as connection:
            parent = (
                connection.execute(
                    select(session_table).where(session_table.c.session_id == session_id, session_table.c.owner_id == owner_id)
                )
                .mappings()
                .first()
            )
            if parent is None:
                return {"found": False, "session_id": session_id, "children": [], "child_references": []}
            child_limit = max(1, min(int(limit), 500))
            alias = LiveSessionThreadAlias.__table__
            thread = LiveSessionThread.__table__

            frontier_session_ids: list[str] = [session_id]
            frontier_native_ids: set[str] = set()
            if parent["provider_session_id"]:
                frontier_native_ids.add(str(parent["provider_session_id"]).strip())
            for parent_alias in connection.execute(
                select(alias.c.alias_value)
                .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
                .where(
                    thread.c.session_id == session_id,
                    alias.c.alias_kind == "provider_session_id",
                )
            ).scalars():
                cleaned = str(parent_alias or "").strip()
                if cleaned:
                    frontier_native_ids.add(cleaned)
            frontier_native_ids.discard("")

            visited_ids: set[str] = {session_id}
            rows: list[Mapping[str, Any]] = []
            for _depth in range(8):
                if (not frontier_session_ids and not frontier_native_ids) or len(rows) >= child_limit:
                    break
                parent_match_clauses = []
                if frontier_session_ids:
                    parent_match_clauses.append(session_table.c.subagent_parent_session_id.in_(frontier_session_ids))
                if frontier_native_ids:
                    parent_match_clauses.append(session_table.c.subagent_parent_provider_session_id.in_(sorted(frontier_native_ids)))
                hop_rows = (
                    connection.execute(
                        select(
                            session_table.c.session_id,
                            session_table.c.provider,
                            session_table.c.provider_session_id,
                            session_table.c.started_at,
                            session_table.c.last_activity_at,
                            session_table.c.ended_at,
                            session_table.c.user_messages,
                            session_table.c.assistant_messages,
                            session_table.c.tool_calls,
                            session_table.c.summary_title,
                            session_table.c.first_user_message_preview,
                            session_table.c.last_visible_text_preview,
                            session_table.c.subagent_parent_session_id,
                            session_table.c.subagent_parent_provider_session_id,
                            session_table.c.subagent_parent_tool_call_id,
                            session_table.c.subagent_run_id,
                        )
                        .where(
                            or_(*parent_match_clauses),
                            or_(
                                session_table.c.is_subagent == 1,
                                primary_worker_only_clause(session_table, LiveSessionThread.__table__),
                            ),
                            session_table.c.owner_id == owner_id,
                            session_table.c.machine_id == parent["machine_id"],
                            or_(
                                session_table.c.provider == parent["provider"],
                                session_table.c.subagent_run_id.is_not(None),
                                session_table.c.origin_kind == "hatch_automation",
                            ),
                            session_table.c.session_id.notin_(visited_ids),
                        )
                        .order_by(session_table.c.started_at.asc(), session_table.c.session_id.asc())
                        .limit(child_limit - len(rows))
                    )
                    .mappings()
                    .all()
                )
                if not hop_rows:
                    break
                next_session_ids: list[str] = []
                next_native_ids: set[str] = set()
                for row in hop_rows:
                    cid = str(row["session_id"])
                    if cid in visited_ids:
                        continue
                    visited_ids.add(cid)
                    rows.append(row)
                    next_session_ids.append(cid)
                    if row["provider_session_id"]:
                        cleaned_native = str(row["provider_session_id"]).strip()
                        if cleaned_native:
                            next_native_ids.add(cleaned_native)
                if next_session_ids:
                    for hop_alias in connection.execute(
                        select(alias.c.alias_value)
                        .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
                        .where(
                            thread.c.session_id.in_(next_session_ids),
                            alias.c.alias_kind == "provider_session_id",
                        )
                    ).scalars():
                        cleaned = str(hop_alias or "").strip()
                        if cleaned:
                            next_native_ids.add(cleaned)
                frontier_session_ids = next_session_ids
                frontier_native_ids = next_native_ids

            child_ids = [str(row["session_id"]) for row in rows]
            alias_map: dict[str, str] = {
                str(row["session_id"]): str(row["provider_session_id"]) for row in rows if row["provider_session_id"]
            }
            native_to_child_session_id: dict[str, str] = {}
            for row in rows:
                cid = str(row["session_id"])
                for variant in _subagent_native_variants(row["provider_session_id"]):
                    native_to_child_session_id.setdefault(variant, cid)
            if child_ids:
                for alias_row in connection.execute(
                    select(thread.c.session_id, alias.c.alias_value)
                    .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
                    .where(
                        thread.c.session_id.in_(child_ids),
                        alias.c.alias_kind == "provider_session_id",
                    )
                ).mappings():
                    cid = str(alias_row["session_id"])
                    alias_map.setdefault(cid, str(alias_row["alias_value"]))
                    for variant in _subagent_native_variants(alias_row["alias_value"]):
                        native_to_child_session_id.setdefault(variant, cid)

            enriched_by_child = _enrich_subagent_child_stats(connection, child_ids=child_ids, now=datetime.now(UTC))
            spawn_facts = _delegation_fact_rows(connection, session_id=session_id)
            references: list[dict[str, Any]] = []
            children_by_tool_call: dict[str, list[str]] = {}
            for row in rows:
                tool_call_id = str(row["subagent_parent_tool_call_id"] or "").strip()
                if tool_call_id:
                    children_by_tool_call.setdefault(tool_call_id, []).append(str(row["session_id"]))
            metadata_by_native: dict[str, dict[str, Any]] = {}
            for fact in spawn_facts:
                payload = _delegation_payload(fact)
                if not isinstance(payload, dict) or not isinstance(payload.get("children"), list):
                    continue
                for child in payload["children"]:
                    if not isinstance(child, Mapping):
                        continue
                    native_id = str(child.get("provider_session_id") or "").strip()
                    if not native_id:
                        continue
                    metadata = child.get("metadata") if isinstance(child.get("metadata"), dict) else {}
                    for variant in _subagent_native_variants(native_id):
                        metadata_by_native.setdefault(variant, metadata)
                    resolved = next(
                        (child_id for child_id, value in alias_map.items() if native_id in _subagent_native_variants(value)),
                        None,
                    )
                    if resolved is None:
                        parent_tool_call_id = str(child.get("parent_tool_call_id") or "").strip()
                        tool_candidates = children_by_tool_call.get(parent_tool_call_id, []) if parent_tool_call_id else []
                        if len(tool_candidates) == 1:
                            resolved = tool_candidates[0]
                    references.append(
                        {
                            "session_id": resolved,
                            "provider_session_id": native_id,
                            "parent_tool_call_id": child.get("parent_tool_call_id"),
                            "metadata": metadata,
                            "kind": fact["kind"],
                            "source_epoch": fact["source_epoch"],
                            "source_position": fact["source_position"],
                            "at": fact["at"],
                        }
                    )
                    if len(references) >= _SESSION_READ_DELEGATION_FACT_LIMIT:
                        break
                if len(references) >= _SESSION_READ_DELEGATION_FACT_LIMIT:
                    break

            def _meta_str(meta: Mapping[str, Any], key: str) -> str | None:
                raw_val = meta.get(key)
                if isinstance(raw_val, str) and raw_val.strip():
                    return raw_val.strip()
                return None

            children: list[dict[str, Any]] = []
            for row in rows:
                cid = str(row["session_id"])
                native_key = alias_map.get(cid, "")
                extra = enriched_by_child.get(cid) or {}
                merged_metadata = dict(metadata_by_native.get(native_key) or {})
                child_meta = extra.get("metadata")
                if isinstance(child_meta, Mapping):
                    merged_metadata.update(dict(child_meta))
                parent_agent_id = extra.get("parent_agent_id")
                if not isinstance(parent_agent_id, str) or not parent_agent_id.strip():
                    raw_parent_agent = merged_metadata.get("parent_agent_id") or merged_metadata.get("parentAgentId")
                    parent_agent_id = (
                        str(raw_parent_agent).strip() if isinstance(raw_parent_agent, str) and raw_parent_agent.strip() else None
                    )
                resolved_parent_session_id = str(row["subagent_parent_session_id"] or session_id)
                if parent_agent_id:
                    for variant in _subagent_native_variants(parent_agent_id):
                        candidate_parent = native_to_child_session_id.get(variant)
                        if candidate_parent and candidate_parent != cid:
                            resolved_parent_session_id = candidate_parent
                            break
                duration_ms = extra.get("duration_ms")
                if duration_ms is None and row["started_at"] is not None and row["ended_at"] is not None:
                    started_dt = _parse_iso_utc(row["started_at"])
                    ended_dt = _parse_iso_utc(row["ended_at"])
                    if started_dt is not None and ended_dt is not None:
                        delta_ms = int(round((ended_dt - started_dt).total_seconds() * 1000))
                        if delta_ms >= 0:
                            duration_ms = delta_ms
                is_antigravity = str(row["provider"] or "").strip().lower() == "antigravity"
                agent_type = extra.get("agent_type") or _meta_str(merged_metadata, "agent_type")
                if not agent_type and is_antigravity:
                    agent_type = _meta_str(merged_metadata, "role")
                description = extra.get("description") or _meta_str(merged_metadata, "description")
                if not description and is_antigravity:
                    description = _meta_str(merged_metadata, "name")
                model = extra.get("model") or _meta_str(merged_metadata, "model")
                children.append(
                    {
                        "session_id": cid,
                        "provider": row["provider"],
                        "provider_session_id": alias_map.get(cid),
                        "parent_session_id": resolved_parent_session_id,
                        "parent_tool_call_id": row["subagent_parent_tool_call_id"],
                        "parent_agent_id": parent_agent_id,
                        "run_id": row["subagent_run_id"],
                        "agent_type": agent_type,
                        "description": description,
                        "model": model,
                        "is_fork": extra.get("is_fork"),
                        "spawn_depth": extra.get("spawn_depth"),
                        "finished": extra.get("finished"),
                        "live_status": extra.get("live_status"),
                        "duration_ms": duration_ms,
                        "input_tokens": extra.get("input_tokens"),
                        "output_tokens": extra.get("output_tokens"),
                        "total_tokens": extra.get("total_tokens"),
                        "context_tokens": extra.get("context_tokens"),
                        "context_window": extra.get("context_window"),
                        "started_at": self._iso_or_none(row["started_at"]),
                        "last_activity_at": self._iso_or_none(row["last_activity_at"]),
                        "ended_at": self._iso_or_none(row["ended_at"]),
                        "user_messages": int(row["user_messages"] or 0),
                        "assistant_messages": int(row["assistant_messages"] or 0),
                        "tool_calls": int(row["tool_calls"] or 0),
                        "title": description or row["summary_title"],
                        "first_user_message_preview": row["first_user_message_preview"],
                        "last_visible_text_preview": row["last_visible_text_preview"],
                        "metadata": merged_metadata,
                    }
                )
            return {"found": True, "session_id": session_id, "children": children, "child_references": references}

    def resolve_session_alias(self, *, provider_session_id: str, owner_id: int) -> dict[str, Any]:
        """Resolve a provider-native session id alias to its Longhouse session id.

        Read-side counterpart of the ``provider_session_id`` thread-alias upserts:
        callers holding only the id a provider handed the user resolve it here.
        Primary-key lookups happen before this everywhere, so this never shadows
        a real Longhouse id.
        """

        observed_at = datetime.now(UTC)
        alias = LiveSessionThreadAlias.__table__
        thread = LiveSessionThread.__table__
        live = LiveSession.__table__
        storage = StorageSession.__table__
        # A source replacement retires the predecessor session but keeps its
        # row and native id; it is never what a provider-native id names.
        retired = or_(storage.c.raw_state == "retired", storage.c.render_state == "retired")
        with _read_snapshot(self.engine) as connection:
            row = (
                connection.execute(
                    select(thread.c.session_id)
                    .select_from(alias.join(thread, alias.c.thread_id == thread.c.id))
                    .where(alias.c.alias_kind == "provider_session_id")
                    .where(alias.c.alias_value == provider_session_id)
                    .where(~select(storage.c.session_id).where(storage.c.session_id == thread.c.session_id, retired).exists())
                    .where(
                        or_(
                            select(live.c.session_id)
                            .where(live.c.session_id == thread.c.session_id, live.c.owner_id == str(owner_id))
                            .exists(),
                            select(storage.c.session_id)
                            .where(storage.c.session_id == thread.c.session_id, storage.c.owner_id == str(owner_id))
                            .exists(),
                        )
                    )
                    .order_by(alias.c.last_seen_at.desc(), alias.c.id.desc())
                    .limit(1)
                )
                .mappings()
                .first()
            )
            if row is None:
                candidates = (
                    connection.execute(
                        select(storage.c.session_id)
                        .where(
                            storage.c.provider_session_id == provider_session_id,
                            storage.c.owner_id == str(owner_id),
                            ~retired,
                        )
                        .limit(2)
                    )
                    .mappings()
                    .all()
                )
                row = candidates[0] if len(candidates) == 1 else None
            return {
                "commit_seq": str(_current_commit_seq(connection)),
                "observed_at": observed_at.isoformat(),
                "found": row is not None,
                "session_id": str(row["session_id"]) if row is not None else None,
            }

    def list_owned_sessions(self, *, owner_id: str, after_session_id: str | None, limit: int) -> dict[str, Any]:
        """Page every session bound to one owner, including deleted ones.

        The timeline listing hides archived, snoozed, hidden, and tombstoned
        sessions. A user deleting their history means those too, so this listing
        applies no user_state filter and pages forward by session id: each row
        is visited once even while rows change underneath the walk.
        """

        sessions = StorageSession.__table__
        tombstones = LiveSessionTombstone.__table__
        with _read_snapshot(self.engine) as connection:
            statement = select(
                sessions.c.session_id,
                sessions.c.tenant_id,
                sessions.c.owner_id,
            ).where(sessions.c.owner_id == owner_id)
            if after_session_id is not None:
                statement = statement.where(sessions.c.session_id > after_session_id)
            found = list(connection.execute(statement.order_by(sessions.c.session_id.asc()).limit(limit + 1)).mappings().all())
            has_more = len(found) > limit
            found = found[:limit]
            rows = []
            for row in found:
                session_key = str(row["session_id"])
                deleted = connection.execute(select(tombstones.c.session_id).where(tombstones.c.session_id == session_key)).first()
                rows.append(
                    {
                        "session_id": session_key,
                        "tenant_id": str(row["tenant_id"]),
                        "owner_id": str(row["owner_id"]),
                        "deleted": deleted is not None,
                    }
                )
            return {
                "sessions": rows,
                "has_more": has_more,
                "commit_seq": str(_current_commit_seq(connection)),
            }


def _served_read_probe_session(connection: Any) -> dict[str, str] | None:
    """The newest stored, timeline-visible session with an owner: what the cutover probe reads the way a page does.

    Stored sessions, not timeline cards: the card projection runs after commit, and every session with a
    transcript has a stored row. Its owner follows the detail read's rule (the live-session owner, else the
    stored one), so the reads that follow ask as the user who sees it. None on a tenant with no owned session.
    """

    storage = StorageSession.__table__
    live = LiveSession.__table__
    owner = func.coalesce(live.c.owner_id, storage.c.owner_id)
    row = connection.execute(
        select(storage.c.session_id, owner.label("owner_id"))
        .select_from(storage.outerjoin(live, live.c.session_id == storage.c.session_id))
        .where(
            storage.c.user_hidden_from_timeline == 0,
            storage.c.hidden_from_default_timeline == 0,
            owner.is_not(None),
        )
        .order_by(storage.c.last_activity_at.desc(), storage.c.session_id.desc())
        .limit(1)
    ).first()
    if row is None or not str(row.owner_id).strip().isdecimal():
        return None
    return {"session_id": str(row.session_id), "owner_id": str(row.owner_id).strip()}
