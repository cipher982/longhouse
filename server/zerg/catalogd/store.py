"""Synchronous catalog operations executed on catalogd's dedicated DB thread."""

from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any

from sqlalchemy import Engine
from sqlalchemy import MetaData
from sqlalchemy import delete
from sqlalchemy import update

# Preserved module-level bindings imported externally or patched by tests.
from zerg.catalogd.models import StorageSession as StorageSession
from zerg.catalogd.state_writer import _advance_commit_seq as _advance_commit_seq
from zerg.catalogd.state_writer import _bind_control_evidence_identities as _bind_control_evidence_identities
from zerg.catalogd.state_writer import _current_commit_seq as _current_commit_seq
from zerg.catalogd.state_writer import _shadow_facts_from_heartbeat as _shadow_facts_from_heartbeat
from zerg.catalogd.state_writer import prepare_heartbeat_evidence as prepare_heartbeat_evidence
from zerg.catalogd.store_mixins._common import _CONTROL_LEASE_TTL as _CONTROL_LEASE_TTL
from zerg.catalogd.store_mixins._common import _TRUTHY_ENV as _TRUTHY_ENV
from zerg.catalogd.store_mixins._common import ACTIVE_PROJECTORS as ACTIVE_PROJECTORS
from zerg.catalogd.store_mixins._common import DEVICE_TOKEN_LIMIT_PER_OWNER as DEVICE_TOKEN_LIMIT_PER_OWNER
from zerg.catalogd.store_mixins._common import SEARCH_CLAIM_WALK_BACKLOG as SEARCH_CLAIM_WALK_BACKLOG
from zerg.catalogd.store_mixins._common import SEARCH_REPROJECT_SETTLE as SEARCH_REPROJECT_SETTLE
from zerg.catalogd.store_mixins._common import SEMANTIC_PROJECTOR_ID as SEMANTIC_PROJECTOR_ID
from zerg.catalogd.store_mixins._common import SOURCE_RESUME_MAX_SOURCES as SOURCE_RESUME_MAX_SOURCES
from zerg.catalogd.store_mixins._common import STORAGE_SESSION_READ_SCOPES as STORAGE_SESSION_READ_SCOPES
from zerg.catalogd.store_mixins._common import _resolve_session_owner_id as _resolve_session_owner_id
from zerg.catalogd.store_mixins._common import _session_explicitly_belongs_to_owner as _session_explicitly_belongs_to_owner
from zerg.catalogd.store_mixins._common import _StageTimer as _StageTimer
from zerg.catalogd.store_mixins._common import _write_transaction as _write_transaction
from zerg.catalogd.store_mixins._common import storage_projectors_for_provider as storage_projectors_for_provider
from zerg.catalogd.store_mixins._console_turns import _enqueue_console_wake_turn as _enqueue_console_wake_turn
from zerg.catalogd.store_mixins._console_turns import _settle_console_turn as _settle_console_turn
from zerg.catalogd.store_mixins._provider_facts import _LATEST_PROVIDER_FACT_LIMITS as _LATEST_PROVIDER_FACT_LIMITS
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_LATEST_FACT_KINDS as _SESSION_READ_LATEST_FACT_KINDS
from zerg.catalogd.store_mixins._provider_facts import PERMANENT_FAILURE_RETRY_INTERVAL as PERMANENT_FAILURE_RETRY_INTERVAL
from zerg.catalogd.store_mixins._provider_facts import _bind_spawn_child as _bind_spawn_child
from zerg.catalogd.store_mixins._provider_facts import _latest_provider_facts_by_session as _latest_provider_facts_by_session
from zerg.catalogd.store_mixins._provider_facts import _session_media_ref_dto as _session_media_ref_dto
from zerg.catalogd.store_mixins._runtime_delegation import TERMINAL_DELEGATION_STATUSES as TERMINAL_DELEGATION_STATUSES
from zerg.catalogd.store_mixins._runtime_delegation import _delegation_active_summary as _delegation_active_summary
from zerg.catalogd.store_mixins._runtime_delegation import _extract_activity_head_state as _extract_activity_head_state
from zerg.catalogd.store_mixins._runtime_delegation import _extract_terminal_task_notifications as _extract_terminal_task_notifications
from zerg.catalogd.store_mixins._runtime_delegation import _is_interim_task_notification as _is_interim_task_notification
from zerg.catalogd.store_mixins._runtime_delegation import _lookup_terminal_task_notification as _lookup_terminal_task_notification
from zerg.catalogd.store_mixins._session_facts import _assemble_session_facts as _assemble_session_facts
from zerg.catalogd.store_mixins._session_facts import _raw_transcript_heads as _raw_transcript_heads
from zerg.catalogd.store_mixins._storage_render import _NEWEST_SCOPED_SPAWN_FACTS as _NEWEST_SCOPED_SPAWN_FACTS
from zerg.catalogd.store_mixins._storage_render import _ORPHANS_BY_PARENT_NATIVE_ID as _ORPHANS_BY_PARENT_NATIVE_ID
from zerg.catalogd.store_mixins._storage_render import _ORPHANS_BY_PARENT_SOURCE as _ORPHANS_BY_PARENT_SOURCE
from zerg.catalogd.store_mixins._storage_render import _PROJECTOR_ROWS_BY_CLAIM_TOKEN as _PROJECTOR_ROWS_BY_CLAIM_TOKEN
from zerg.catalogd.store_mixins._storage_render import _SESSIONS_BY_SOURCE_ID as _SESSIONS_BY_SOURCE_ID
from zerg.catalogd.store_mixins._storage_render import MAX_TITLE_ATTEMPTS as MAX_TITLE_ATTEMPTS
from zerg.catalogd.store_mixins._storage_render import RETRYABLE_TITLE_ROW_ERRORS as RETRYABLE_TITLE_ROW_ERRORS
from zerg.catalogd.store_mixins._storage_render import TITLE_ROW_TRANSIENT_RETRY_DELAY as TITLE_ROW_TRANSIENT_RETRY_DELAY
from zerg.catalogd.store_mixins._storage_render import _advance_transcript_revision as _advance_transcript_revision
from zerg.catalogd.store_mixins._storage_render import _projector_repair_predicates as _projector_repair_predicates
from zerg.catalogd.store_mixins._storage_render import (
    _resolve_session_id_by_provider_session_id as _resolve_session_id_by_provider_session_id,
)
from zerg.catalogd.store_mixins._storage_render import _resolve_session_id_by_source_path as _resolve_session_id_by_source_path
from zerg.catalogd.store_mixins._storage_render import _storage_title_candidate_clause as _storage_title_candidate_clause
from zerg.catalogd.store_mixins._storage_render import adopt_orphan_subagents_once as adopt_orphan_subagents_once
from zerg.catalogd.store_mixins._storage_render import (
    release_human_roots_from_worker_flag_once as release_human_roots_from_worker_flag_once,
)
from zerg.catalogd.store_mixins.accounts import AccountsMixin
from zerg.catalogd.store_mixins.ingest import IngestMixin
from zerg.catalogd.store_mixins.inputs import InputsMixin
from zerg.catalogd.store_mixins.interactions import InteractionsMixin
from zerg.catalogd.store_mixins.launch import LaunchMixin
from zerg.catalogd.store_mixins.legacy import LegacyMigrationMixin
from zerg.catalogd.store_mixins.machines import MachinesMixin
from zerg.catalogd.store_mixins.projectors import ProjectorsMixin
from zerg.catalogd.store_mixins.render_shadow import RenderShadowMixin
from zerg.catalogd.store_mixins.sessions import SessionsMixin
from zerg.catalogd.store_mixins.storage import StorageMixin
from zerg.catalogd.store_mixins.transcript_chunks import TranscriptChunksMixin
from zerg.models.live_store import LiveArchiveOutbox

__all__ = ["CatalogStore", "DEVICE_TOKEN_LIMIT_PER_OWNER"]


class CatalogStore(
    AccountsMixin,
    MachinesMixin,
    InteractionsMixin,
    LaunchMixin,
    InputsMixin,
    SessionsMixin,
    IngestMixin,
    StorageMixin,
    ProjectorsMixin,
    RenderShadowMixin,
    TranscriptChunksMixin,
    LegacyMigrationMixin,
):
    """Small product operations over the bounded catalog.

    Methods are deliberately synchronous: the daemon invokes mutations on one
    executor and explicitly read-only operations on a separate bounded pool,
    keeping SQLite work off the asyncio socket loop while WAL readers remain
    available during background writes.
    """

    def reset_e2e_user_data(self) -> dict[str, object]:
        """Clear browser-test product state while retaining its authority.

        Catalogd remains the only SQLite owner.  The E2E Runtime Host keeps the
        dev user and device tokens created by Playwright;
        every session/fact/interaction row is removed between tests.
        """

        if os.getenv("ENVIRONMENT", "").strip() != "test:e2e" or os.getenv("TESTING", "").strip().lower() not in _TRUTHY_ENV:
            raise ValueError("E2E catalog reset is available only in test:e2e")
        metadata = MetaData()
        metadata.reflect(bind=self.engine)
        preserved = {"catalog_meta", "users", "device_tokens"}
        cleared: list[str] = []
        with self.engine.connect() as connection:
            connection.exec_driver_sql("PRAGMA foreign_keys=OFF")
            try:
                for table in reversed(metadata.sorted_tables):
                    if table.name in preserved:
                        continue
                    connection.execute(table.delete())
                    cleared.append(table.name)
                connection.commit()
            finally:
                connection.exec_driver_sql("PRAGMA foreign_keys=ON")
        from zerg.catalogd.schema import initialize_catalog_schema

        initialize_catalog_schema(self.engine)
        return {"reset": True, "tables_cleared": sorted(cleared)}

    def retire_archive_outbox(self) -> dict[str, int | str]:
        """Remove dead monolith projections and retain launch rows only as completed receipts."""

        table = LiveArchiveOutbox.__table__
        observed_at = datetime.now(UTC)
        obsolete_kinds = ("heartbeat_stamp.v1", "runtime_event.v1", "session_input_receipt.v1")
        launch_kinds = ("managed_local_launch.v1",)
        with _write_transaction(self.engine) as connection:
            deleted = connection.execute(delete(table).where(table.c.kind.in_(obsolete_kinds))).rowcount or 0
            completed = (
                connection.execute(
                    update(table)
                    .where(table.c.kind.in_(launch_kinds), table.c.drained_at.is_(None))
                    .values(drained_at=table.c.created_at, last_error=None)
                ).rowcount
                or 0
            )
            pruned = (
                connection.execute(
                    delete(table).where(
                        table.c.kind.in_(launch_kinds),
                        table.c.drained_at.isnot(None),
                        table.c.drained_at < observed_at - timedelta(days=30),
                    )
                ).rowcount
                or 0
            )
            commit_seq = _advance_commit_seq(connection, observed_at) if deleted or completed or pruned else _current_commit_seq(connection)
            return {
                "deleted": int(deleted),
                "completed": int(completed),
                "pruned": int(pruned),
                "commit_seq": str(commit_seq),
            }

    def __init__(self, engine: Engine) -> None:
        self.engine = engine
        # Lower bound of heartbeat stamps that may still carry raw_json; None sweeps all.
        # Newest-first search claims resume their session walk below the
        # newest row the previous walk could claim; see SEARCH_CLAIM_WALK_RESTART.
        self._search_walk_floor: datetime | None = None
        self._search_walk_started = 0.0
        self._search_claim_turn = 0

    @staticmethod
    def _resolve_session_owner_id(connection: Any, *, session_id: str) -> str | None:
        """Resolve the durable owner binding for one session, or None when unbound."""

        return _resolve_session_owner_id(connection, session_id=session_id)

    @staticmethod
    def _session_explicitly_belongs_to_owner(connection: Any, *, session_id: str, owner_id: int) -> bool:
        """Fail closed unless a durable row explicitly binds the session owner."""

        return _session_explicitly_belongs_to_owner(connection, session_id=session_id, owner_id=owner_id)

    def checkpoint_passive(self) -> dict[str, int]:
        """Run a non-blocking WAL checkpoint owned by catalogd."""

        with self.engine.connect() as connection:
            busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(PASSIVE)").one()
        return {
            "busy": int(busy),
            "log_frames": int(log_frames),
            "checkpointed_frames": int(checkpointed_frames),
        }

    def checkpoint_truncate(self, *, busy_timeout_ms: int | None = None) -> dict[str, int]:
        """Reclaim the WAL file itself.

        PASSIVE checkpoints reuse WAL space but never shrink the file, so the
        on-disk WAL only ever records its own high-water mark -- 692 MB on the
        dogfood tenant, long after the burst that caused it. TRUNCATE is the only
        mode that gives the space back. It blocks, so callers run it when the
        writer is idle or on the writer's own turn with a short
        `busy_timeout_ms`, and treat `busy` as "try again later", never as an
        error.
        """

        with self.engine.connect() as connection:
            if busy_timeout_ms is None:
                busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(TRUNCATE)").one()
            else:
                previous = connection.exec_driver_sql("PRAGMA busy_timeout").scalar()
                connection.exec_driver_sql(f"PRAGMA busy_timeout={int(busy_timeout_ms)}")
                try:
                    busy, log_frames, checkpointed_frames = connection.exec_driver_sql("PRAGMA wal_checkpoint(TRUNCATE)").one()
                finally:
                    connection.exec_driver_sql(f"PRAGMA busy_timeout={int(previous)}")
        return {
            "busy": int(busy),
            "log_frames": int(log_frames),
            "checkpointed_frames": int(checkpointed_frames),
        }
