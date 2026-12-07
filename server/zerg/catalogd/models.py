"""Catalogd-exclusive storage-v2 manifest models.

These tables deliberately do not live on ``LiveBase``: Runtime Host legacy
initialization still owns that metadata during the cutover, while only catalogd
may create or open storage-v2 catalog tables.
"""

from sqlalchemy import BigInteger
from sqlalchemy import Column
from sqlalchemy import DateTime
from sqlalchemy import Index
from sqlalchemy import Integer
from sqlalchemy import String
from sqlalchemy import Text
from sqlalchemy import UniqueConstraint
from sqlalchemy.orm import declarative_base
from sqlalchemy.sql import text

CatalogBase = declarative_base()


class FactHead(CatalogBase):
    """Current bounded candidate from one reducer fact source."""

    __tablename__ = "fact_heads"

    family = Column(String(32), primary_key=True)
    subject_key = Column(String(1024), primary_key=True)
    source = Column(String(64), primary_key=True)
    source_epoch = Column(String(255), primary_key=True, server_default=text("''"))
    session_id = Column(String(255), nullable=True)
    ordering_mode = Column(String(16), nullable=False)
    source_seq = Column(BigInteger, nullable=True)
    evidence_hash = Column(String(64), nullable=False)
    observed_at = Column(DateTime(timezone=True), nullable=True)
    valid_until = Column(DateTime(timezone=True), nullable=True)
    value_json = Column(Text, nullable=False)
    raw_locator = Column(String(1024), nullable=True)
    updated_commit_seq = Column(BigInteger, nullable=False)
    received_at = Column(DateTime(timezone=True), nullable=False)

    __table_args__ = (
        Index("ix_fact_heads_subject", "family", "subject_key"),
        Index("ix_fact_heads_family_recent", "family", "updated_commit_seq"),
        Index("ix_fact_heads_session_family_recent", "session_id", "family", "updated_commit_seq"),
    )


class FactReceipt(CatalogBase):
    """Bounded duplicate/conflict window for one fact-head candidate."""

    __tablename__ = "fact_receipts"

    id = Column(Integer, primary_key=True, autoincrement=True)
    family = Column(String(32), nullable=False)
    subject_key = Column(String(1024), nullable=False)
    source = Column(String(64), nullable=False)
    source_epoch = Column(String(255), nullable=False, server_default=text("''"))
    position_key = Column(String(64), nullable=False)
    source_seq = Column(BigInteger, nullable=True)
    dedupe_key = Column(String(64), nullable=False)
    evidence_hash = Column(String(64), nullable=False)
    received_at = Column(DateTime(timezone=True), nullable=False)
    commit_seq = Column(BigInteger, nullable=False)

    __table_args__ = (
        UniqueConstraint(
            "family",
            "subject_key",
            "source",
            "source_epoch",
            "dedupe_key",
            name="uq_fact_receipt_candidate_dedupe",
        ),
        UniqueConstraint(
            "family",
            "subject_key",
            "source",
            "source_epoch",
            "position_key",
            name="uq_fact_receipt_candidate_position",
        ),
        Index(
            "ix_fact_receipts_candidate_recent",
            "family",
            "subject_key",
            "source",
            "source_epoch",
            "id",
        ),
    )


class FactConflict(CatalogBase):
    """Bounded, explainable reuse of one source position with new content."""

    __tablename__ = "fact_conflicts"

    id = Column(Integer, primary_key=True, autoincrement=True)
    family = Column(String(32), nullable=False)
    subject_key = Column(String(1024), nullable=False)
    source = Column(String(64), nullable=False)
    source_epoch = Column(String(255), nullable=False, server_default=text("''"))
    position_key = Column(String(64), nullable=False)
    source_seq = Column(BigInteger, nullable=True)
    conflict_kind = Column(String(32), nullable=False)
    existing_hash = Column(String(64), nullable=False)
    incoming_hash = Column(String(64), nullable=False)
    detected_at = Column(DateTime(timezone=True), nullable=False)
    commit_seq = Column(BigInteger, nullable=False)

    __table_args__ = (
        UniqueConstraint(
            "family",
            "subject_key",
            "source",
            "source_epoch",
            "position_key",
            "incoming_hash",
            name="uq_fact_conflict_position_hash",
        ),
        Index(
            "ix_fact_conflicts_candidate_recent",
            "family",
            "subject_key",
            "source",
            "source_epoch",
            "id",
        ),
    )


class FactParityDelta(CatalogBase):
    """Bounded candidate-level diagnostic; never a served state projection."""

    __tablename__ = "fact_parity_deltas"

    delta_key = Column(String(64), primary_key=True)
    family = Column(String(32), nullable=False)
    subject_key = Column(String(1024), nullable=False)
    source = Column(String(64), nullable=False)
    source_epoch = Column(String(255), nullable=False, server_default=text("''"))
    axis = Column(String(64), nullable=False)
    reason = Column(String(32), nullable=False)
    legacy_fingerprint = Column(String(64), nullable=False)
    shadow_head_hash = Column(String(64), nullable=False)
    detected_at = Column(DateTime(timezone=True), nullable=False)
    commit_seq = Column(BigInteger, nullable=False)

    __table_args__ = (
        Index("ix_fact_parity_deltas_recent", "commit_seq", "delta_key"),
        Index("ix_fact_parity_deltas_candidate", "family", "subject_key"),
    )


class StorageSession(CatalogBase):
    """One denormalized session row for timeline and storage convergence."""

    __tablename__ = "sessions"

    session_id = Column(String(36), primary_key=True)
    tenant_id = Column(String(255), nullable=False, index=True)
    owner_id = Column(String(64), nullable=True, index=True)
    provider = Column(String(32), nullable=False, index=True)
    # Native identity from the source descriptor also exists for cold Shadow
    # archives, which have no managed thread or live thread alias.
    provider_session_id = Column(String(255), nullable=True)
    environment = Column(String(32), nullable=False, server_default=text("'local'"), index=True)
    machine_id = Column(String(255), nullable=False, index=True)
    project = Column(String(255), nullable=True, index=True)
    cwd = Column(Text, nullable=True)
    git_repo = Column(String(500), nullable=True)
    git_branch = Column(String(255), nullable=True)
    # The provider CLI's own release that wrote this session (claude/codex).
    # Null on rows that predate it or came from providers without a CLI release.
    provider_version = Column(String(64), nullable=True)
    started_at = Column(DateTime(timezone=True), nullable=False, index=True)
    last_activity_at = Column(DateTime(timezone=True), nullable=False, index=True)
    ended_at = Column(DateTime(timezone=True), nullable=True)
    user_messages = Column(Integer, nullable=False, server_default=text("0"))
    assistant_messages = Column(Integer, nullable=False, server_default=text("0"))
    tool_calls = Column(Integer, nullable=False, server_default=text("0"))
    summary_title = Column(String(255), nullable=True)
    anchor_title = Column(String(255), nullable=True)
    # Who wrote the frozen anchor: "ai" (Longhouse LLM) or "provider" (the
    # CLI's own title). Absent on rows frozen before provider titles existed.
    anchor_title_source = Column(String(16), nullable=True)
    title_attempt_count = Column(Integer, nullable=False, server_default=text("0"))
    title_last_attempt_at = Column(DateTime(timezone=True), nullable=True)
    title_retry_at = Column(DateTime(timezone=True), nullable=True, index=True)
    title_last_error = Column(String(128), nullable=True)
    # Dependency incidents fence provider-wide title outages from ordinary
    # per-session retry debt.  The incident id is the only authority allowed
    # to re-arm terminal rows after the shared dependency recovers.
    title_dependency_incident_id = Column(String(36), nullable=True, index=True)
    first_user_message_preview = Column(Text, nullable=True)
    # The first user message as AI-title input (whole, or head and tail when
    # long); the preview above stays short for display. NULL before it existed.
    title_source_text = Column(Text, nullable=True)
    last_visible_text_preview = Column(Text, nullable=True)
    # JSON: the current turn's start and running calls, folded from the
    # served render objects' turn tails (storage_v2.turn_state).
    turn_state = Column(Text, nullable=True)
    transcript_revision = Column(BigInteger, nullable=False, server_default=text("0"))
    # 0 means the row predates parser-owned semantic interaction facts. The
    # Runtime Host can replay immutable raw history and advance it to 1.
    semantic_projection_version = Column(Integer, nullable=False, server_default=text("0"))
    current_render_generation = Column(String(36), nullable=True, index=True)
    raw_state = Column(String(16), nullable=False, server_default=text("'pending'"), index=True)
    render_state = Column(String(16), nullable=False, server_default=text("'pending'"), index=True)
    media_state = Column(String(16), nullable=False, server_default=text("'complete'"), index=True)
    missing_media_hashes_json = Column(Text, nullable=False, server_default=text("'[]'"))
    # When the owner last sent input from a composer. Max-write.
    last_user_input_at = Column(DateTime(timezone=True), nullable=True)
    notification_muted = Column(Integer, nullable=False, server_default=text("0"))
    origin_kind = Column(String(64), nullable=True, index=True)
    hidden_from_default_timeline = Column(Integer, nullable=False, server_default=text("0"))
    user_hidden_from_timeline = Column(Integer, nullable=False, server_default=text("0"))
    user_hidden_at = Column(DateTime(timezone=True), nullable=True)
    launch_actor = Column(String(32), nullable=True, index=True)
    launch_surface = Column(String(32), nullable=True, index=True)
    # Subagent lineage — see control-plane/docs/specs/subagent-sessions-as-nested-work.md.
    # The provider id is what the transcript states; the resolved id is filled in
    # once the parent exists here, which may be after the child arrives.
    is_subagent = Column(Integer, nullable=False, server_default=text("0"), index=True)
    # Indexed because orphan adoption filters on these references inside the
    # single-writer transaction. The provider pointer remains raw evidence;
    # the source reference is an internal normalized path identity and is never
    # presented as a native provider id.
    subagent_parent_provider_session_id = Column(String(255), nullable=True, index=True)
    subagent_parent_source_id = Column(String(255), nullable=True, index=True)
    subagent_parent_session_id = Column(String(36), nullable=True, index=True)
    subagent_parent_tool_call_id = Column(String(255), nullable=True)
    subagent_run_id = Column(String(255), nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False, index=True)

    __table_args__ = (
        Index("ix_sessions_timeline", "last_activity_at", "started_at", "session_id"),
        Index(
            "ix_sessions_owner_timeline",
            "owner_id",
            "hidden_from_default_timeline",
            "user_hidden_from_timeline",
            "last_activity_at",
            "session_id",
        ),
        Index("ix_sessions_project_provider", "project", "provider", "last_activity_at"),
        # Parent resolution looks sessions up by provider-native id in one
        # owner/machine scope; without this it scanned every session of the
        # provider (13 ms on david010's 41k rows, per resolution).
        Index("ix_sessions_provider_native_scope", "provider", "provider_session_id", "owner_id", "machine_id"),
    )


class SourceEpoch(CatalogBase):
    """Stable provider-source namespace for immutable storage-v2 ranges."""

    __tablename__ = "source_epochs"

    source_epoch = Column(String(36), primary_key=True)
    tenant_id = Column(String(255), nullable=False)
    machine_id = Column(String(255), nullable=False)
    provider = Column(String(32), nullable=False)
    opaque_source_id = Column(Text, nullable=False)
    range_kind = Column(String(32), nullable=False)
    state = Column(String(16), nullable=False, server_default=text("'open'"), index=True)
    predecessor_source_epoch = Column(String(36), nullable=True, index=True)
    replaced_by_source_epoch = Column(String(36), nullable=True, index=True)
    accepted_through = Column(String(20), nullable=False, server_default=text("'00000000000000000000'"))
    object_count = Column(Integer, nullable=False, server_default=text("0"))
    commit_seq = Column(BigInteger, nullable=False)
    closed_commit_seq = Column(BigInteger, nullable=True)
    opened_at = Column(DateTime(timezone=True), nullable=False)
    closed_at = Column(DateTime(timezone=True), nullable=True)
    close_reason = Column(String(64), nullable=True)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)

    __table_args__ = (
        Index(
            "ix_source_epochs_identity",
            "tenant_id",
            "machine_id",
            "provider",
            "opaque_source_id",
            "opened_at",
        ),
    )


class RawObject(CatalogBase):
    """Durable receipt and manifest row for one sealed immutable envelope."""

    __tablename__ = "raw_objects"

    envelope_id = Column(String(64), primary_key=True)
    tenant_id = Column(String(255), nullable=False)
    session_id = Column(String(36), nullable=False, index=True)
    machine_id = Column(String(255), nullable=False)
    provider = Column(String(32), nullable=False)
    opaque_source_id = Column(Text, nullable=False)
    source_epoch = Column(String(36), nullable=False, index=True)
    range_kind = Column(String(32), nullable=False)
    range_start = Column(String(20), nullable=False)
    range_end = Column(String(20), nullable=False)
    record_count = Column(Integer, nullable=False)
    record_hashes_hash = Column(String(64), nullable=False)
    object_hash = Column(String(64), nullable=False, index=True)
    payload_hash = Column(String(64), nullable=False)
    compressed_hash = Column(String(64), nullable=False)
    object_path = Column(Text, nullable=False)
    uncompressed_size = Column(BigInteger, nullable=False)
    compressed_size = Column(BigInteger, nullable=False)
    provenance_kind = Column(String(32), nullable=False, server_default=text("'native'"))
    media_refs_hash = Column(String(64), nullable=True)
    render_state = Column(String(16), nullable=False, server_default=text("'pending'"))
    media_state = Column(String(16), nullable=False, server_default=text("'complete'"))
    missing_media_hashes_json = Column(Text, nullable=False, server_default=text("'[]'"))
    commit_seq = Column(BigInteger, nullable=False)
    sealed_at = Column(DateTime(timezone=True), nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    # Not indexed on purpose: see RETIRED_AT_TRAP_INDEXES in schema.py.
    retired_at = Column(DateTime(timezone=True), nullable=True)
    retirement_revision = Column(BigInteger, nullable=True)

    __table_args__ = (
        Index(
            "ix_raw_objects_epoch_range",
            "source_epoch",
            "range_start",
            "range_end",
            unique=True,
        ),
        Index("ix_raw_objects_source_identity", "tenant_id", "machine_id", "provider", "opaque_source_id"),
        # Session resolution by source identity knows machine, provider and source
        # id but not tenant, so it cannot use the index above. Without this the
        # planner walked every session of the provider (142 ms per call on
        # david010 with 23k claude sessions, a quarter of all writer time);
        # with it the read is under 1 ms. session_id makes it covering.
        Index("ix_raw_objects_machine_source", "machine_id", "provider", "opaque_source_id", "session_id"),
        # A session's newest rendered commit and newest append are each one
        # backward walk of these (store._raw_transcript_heads), not a pass over
        # every raw object of the session: 83 ms -> under 1 ms for a 15k-object
        # session on david010, on every timeline card and session read.
        Index("ix_raw_objects_session_commit", "session_id", "commit_seq"),
        Index("ix_raw_objects_session_sealed", "session_id", "sealed_at"),
        Index(
            "ix_raw_objects_session_source_order",
            "session_id",
            "machine_id",
            "provider",
            "opaque_source_id",
            "source_epoch",
            "range_start",
            "envelope_id",
        ),
    )


class RenderGeneration(CatalogBase):
    """Parser/order-qualified generation selected atomically per session."""

    __tablename__ = "render_generations"

    generation_id = Column(String(36), primary_key=True)
    session_id = Column(String(36), nullable=False, index=True)
    parser_revision = Column(String(128), nullable=False)
    ordering_revision = Column(String(128), nullable=False)
    state = Column(String(16), nullable=False, index=True)
    source_chain_hash = Column(String(64), nullable=False)
    object_count = Column(Integer, nullable=False, server_default=text("0"))
    event_count = Column(BigInteger, nullable=False, server_default=text("0"))
    first_order_key = Column(Text, nullable=True)
    last_order_key = Column(Text, nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)
    superseded_at = Column(DateTime(timezone=True), nullable=True)

    __table_args__ = (
        UniqueConstraint("session_id", "parser_revision", "ordering_revision", name="uq_render_generation_revision"),
        Index("ix_render_generations_session_state", "session_id", "state", "updated_at"),
    )


class RenderObject(CatalogBase):
    """Manifest for one immutable bounded render object."""

    __tablename__ = "render_objects"

    object_id = Column(String(64), primary_key=True)
    generation_id = Column(String(36), nullable=False, index=True)
    session_id = Column(String(36), nullable=False, index=True)
    source_envelope_id = Column(String(64), nullable=False, index=True)
    object_hash = Column(String(64), nullable=False, index=True)
    payload_hash = Column(String(64), nullable=False)
    object_path = Column(Text, nullable=False)
    uncompressed_size = Column(BigInteger, nullable=False)
    compressed_size = Column(BigInteger, nullable=False)
    event_count = Column(Integer, nullable=False)
    user_messages = Column(Integer, nullable=False, server_default=text("0"))
    assistant_messages = Column(Integer, nullable=False, server_default=text("0"))
    tool_calls = Column(Integer, nullable=False, server_default=text("0"))
    # Unknown for historical objects until verified semantic repair/replay.
    # Who made this object: "host" (the Runtime Host's normalizer rebuilt it
    # from raw) or "laptop" (the render a laptop shipped). NULL on objects from
    # before host authority, all laptop-made.
    render_source = Column(String(16), nullable=True)
    # The parser revision that made this object's records. A generation can
    # hold laptop objects from an older revision until the host rebuilds them.
    object_parser_revision = Column(String(128), nullable=True)
    abandoned_events = Column(Integer, nullable=True)
    first_user_message_preview = Column(Text, nullable=True)
    # Title input for this object's first user message; NULL on older objects.
    first_user_message_title_source = Column(Text, nullable=True)
    last_visible_text_preview = Column(Text, nullable=True)
    # JSON list, one entry per user turn in this object (see
    # storage_v2.render_objects._user_turn). NULL on objects sealed before the
    # turn index existed; the turn index read decodes those objects instead.
    user_turns = Column(Text, nullable=True)
    # JSON: what this object says about the turn in progress
    # (storage_v2.turn_state.turn_tail). NULL on objects sealed before it.
    turn_tail = Column(Text, nullable=True)
    semantic_projection_version = Column(Integer, nullable=False, server_default=text("0"))
    first_order_key = Column(Text, nullable=True)
    last_order_key = Column(Text, nullable=True)
    first_order_time_us = Column(BigInteger, nullable=True)
    first_machine_id = Column(String(255), nullable=True)
    first_provider = Column(String(32), nullable=True)
    first_opaque_source_id = Column(Text, nullable=True)
    first_source_epoch = Column(String(36), nullable=True)
    first_source_position = Column(BigInteger, nullable=True)
    first_event_subordinal = Column(BigInteger, nullable=True)
    last_order_time_us = Column(BigInteger, nullable=True)
    last_machine_id = Column(String(255), nullable=True)
    last_provider = Column(String(32), nullable=True)
    last_opaque_source_id = Column(Text, nullable=True)
    last_source_epoch = Column(String(36), nullable=True)
    last_source_position = Column(BigInteger, nullable=True)
    last_event_subordinal = Column(BigInteger, nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    # Not indexed on purpose: see RETIRED_AT_TRAP_INDEXES in schema.py.
    retired_at = Column(DateTime(timezone=True), nullable=True)
    retirement_revision = Column(BigInteger, nullable=True, index=True)

    __table_args__ = (
        UniqueConstraint("generation_id", "source_envelope_id", name="uq_render_object_generation_source"),
        Index(
            "ix_render_objects_generation_first_order",
            "generation_id",
            "first_order_time_us",
            "first_machine_id",
            "first_provider",
            "first_opaque_source_id",
            "first_source_epoch",
            "first_source_position",
            "first_event_subordinal",
            "object_id",
        ),
        Index(
            "ix_render_objects_generation_last_order",
            "generation_id",
            "last_order_time_us",
            "last_machine_id",
            "last_provider",
            "last_opaque_source_id",
            "last_source_epoch",
            "last_source_position",
            "last_event_subordinal",
        ),
        # Lets the projector repair scan read a generation's newest commit as
        # one index seek; without it that max() walks every object row of the
        # generation (305 s over 41,409 sessions on david010).
        Index("ix_render_objects_generation_commit_seq", "generation_id", "commit_seq"),
    )


class SessionTombstone(CatalogBase):
    """Deletion fence checked by every storage-v2 manifest commit."""

    __tablename__ = "session_tombstones"

    session_id = Column(String(36), primary_key=True)
    deletion_id = Column(String(36), nullable=True, unique=True)
    deletion_revision = Column(BigInteger, nullable=False)
    deleted_at = Column(DateTime(timezone=True), nullable=False)
    reason = Column(String(64), nullable=True)
    commit_seq = Column(BigInteger, nullable=False)


class MediaObject(CatalogBase):
    """Content-addressed media manifest; never stores media bytes."""

    __tablename__ = "media_objects"

    media_hash = Column(String(64), primary_key=True)
    state = Column(String(16), nullable=False, index=True)
    mime_type = Column(String(255), nullable=True)
    byte_size = Column(BigInteger, nullable=True)
    object_path = Column(Text, nullable=True)
    # The derived preview of this object, itself a content-addressed media
    # object. Nullable: an image small enough to serve as-is has no preview, and
    # a non-image never has one.
    thumb_hash = Column(String(64), nullable=True)
    # Set on a preview: the image it was derived from. A preview is reachable
    # only through a parent that names it *and* that it names back, so naming
    # someone else's bytes as your own preview grants nothing.
    derived_from = Column(String(64), nullable=True)
    # Intrinsic pixel size, so a timeline can reserve a row's layout before the
    # bytes arrive. Null for anything that is not an image.
    width = Column(Integer, nullable=True)
    height = Column(Integer, nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    observed_at = Column(DateTime(timezone=True), nullable=False)
    verified_at = Column(DateTime(timezone=True), nullable=True)
    deleted_at = Column(DateTime(timezone=True), nullable=True)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)


class SessionMediaRef(CatalogBase):
    """Stable session-to-media membership independent of transcript parsing."""

    __tablename__ = "session_media_refs"

    id = Column(Integer, primary_key=True, autoincrement=True)
    session_id = Column(String(36), nullable=False, index=True)
    media_hash = Column(String(64), nullable=False, index=True)
    envelope_id = Column(String(64), nullable=True, index=True)
    ref_key = Column(String(255), nullable=False)
    state = Column(String(16), nullable=False, server_default=text("'active'"), index=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    retired_at = Column(DateTime(timezone=True), nullable=True)
    deletion_revision = Column(BigInteger, nullable=True)

    __table_args__ = (
        UniqueConstraint("session_id", "media_hash", "envelope_id", "ref_key", name="uq_session_media_ref"),
        Index("ix_session_media_refs_session_state", "session_id", "state", "id"),
    )


class ProjectorState(CatalogBase):
    """One coalescing desired/completed revision row per projector/session."""

    __tablename__ = "projector_state"

    projector = Column(String(64), primary_key=True)
    session_id = Column(String(36), primary_key=True)
    desired_revision = Column(BigInteger, nullable=False, server_default=text("0"))
    desired_at = Column(DateTime(timezone=True), nullable=True)
    completed_revision = Column(BigInteger, nullable=False, server_default=text("0"))
    claimed_revision = Column(BigInteger, nullable=True)
    claim_token = Column(String(64), nullable=True, index=True)
    worker_id = Column(String(255), nullable=True)
    claim_expires_at = Column(DateTime(timezone=True), nullable=True, index=True)
    status = Column(String(16), nullable=False, server_default=text("'idle'"), index=True)
    failure_count = Column(Integer, nullable=False, server_default=text("0"))
    last_error_code = Column(String(64), nullable=True)
    last_error_message = Column(Text, nullable=True)
    retry_at = Column(DateTime(timezone=True), nullable=True, index=True)
    last_completion_token = Column(String(64), nullable=True)
    last_failure_token = Column(String(64), nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)

    __table_args__ = (
        Index("ix_projector_state_lag", "projector", "completed_revision", "desired_revision", "session_id"),
        # Claims only ever inspect rows whose desired revision is ahead. On a
        # converged corpus that is a tiny subset of projector_state; without a
        # partial index SQLite walks every historical row in updated_at order
        # on each idle poll and holds catalogd's single-writer lane while it
        # does so.
        Index(
            "ix_projector_state_active_claim_order",
            "projector",
            "updated_at",
            "session_id",
            sqlite_where=desired_revision > completed_revision,
        ),
        # Claim RPCs are idempotent. A retry must recognize a token that
        # already completed or failed, but those probes run on every poll.
        # Without token indexes, even an active claim scans the whole
        # historical projector ledger before it can do useful work.
        Index(
            "ix_projector_state_completion_token",
            "projector",
            "last_completion_token",
            sqlite_where=last_completion_token.is_not(None),
        ),
        Index(
            "ix_projector_state_failure_token",
            "projector",
            "last_failure_token",
            sqlite_where=last_failure_token.is_not(None),
        ),
        # Claimers consume oldest work first. The previous lag index starts
        # with two columns compared to each other, so SQLite still had to sort
        # every eligible row before applying LIMIT. This index lets it walk the
        # requested projector in claim order and stop as soon as the bounded
        # batch is full.
        Index("ix_projector_state_claim_order", "projector", "updated_at", "session_id"),
    )


class RuntimeDependencyState(CatalogBase):
    """Durable circuit state for one Runtime Host-owned external dependency."""

    __tablename__ = "runtime_dependency_state"

    use_case = Column(String(64), primary_key=True)
    provider = Column(String(64), primary_key=True)
    model = Column(String(255), primary_key=True)
    credential_binding = Column(String(128), primary_key=True)
    state = Column(String(16), nullable=False, server_default=text("'healthy'"), index=True)
    incident_id = Column(String(36), nullable=True, index=True)
    failure_class = Column(String(64), nullable=True)
    first_failure_at = Column(DateTime(timezone=True), nullable=True)
    last_failure_at = Column(DateTime(timezone=True), nullable=True)
    next_probe_at = Column(DateTime(timezone=True), nullable=True, index=True)
    credential_generation = Column(String(64), nullable=False)
    probe_token = Column(String(36), nullable=True)
    probe_expires_at = Column(DateTime(timezone=True), nullable=True, index=True)
    last_failure_token = Column(String(36), nullable=True)
    last_error = Column(String(255), nullable=True)
    recovered_at = Column(DateTime(timezone=True), nullable=True)
    # One-time repair generation for durable title debt written before the
    # provider-wide dependency circuit existed. Keeping this marker beside
    # the circuit identity prevents legacy LIKE scans on every hot reconcile.
    legacy_repair_version = Column(Integer, nullable=False, server_default=text("0"))
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)

    __table_args__ = (Index("ix_runtime_dependency_incident", "use_case", "state", "incident_id"),)


class ProjectorStoreBinding(CatalogBase):
    """Durable identity of one disposable derived store generation."""

    __tablename__ = "projector_store_bindings"

    projector = Column(String(64), primary_key=True)
    store_id = Column(String(36), nullable=False)
    schema_generation = Column(String(128), nullable=False)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)


class LegacyMigrationRun(CatalogBase):
    """Frozen legacy-corpus inventory and its aggregate migration state."""

    __tablename__ = "legacy_migration_runs"

    run_id = Column(String(36), primary_key=True)
    legacy_high_watermark = Column(String(255), nullable=False)
    expected_session_count = Column(Integer, nullable=False)
    state = Column(String(16), nullable=False, server_default=text("'inventory'"), index=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)
    completed_at = Column(DateTime(timezone=True), nullable=True)


class SessionProviderFact(CatalogBase):
    """A provider-authored fact beside the transcript, keyed by its source line.

    Turn durations, recaps, titles and usage arrive on transcript lines the
    render surface never shows. The engine parses them into typed facts and
    ships them in the envelope that carries their bytes; the catalog keeps one
    immutable row per (session, epoch, position, kind) so an exact replay is a
    no-op and a source replacement cannot collide with the epoch it replaced.
    """

    __tablename__ = "session_provider_facts"
    __table_args__ = (
        UniqueConstraint("session_id", "source_epoch", "source_position", "kind", name="uq_session_provider_facts_source"),
        Index("ix_session_provider_facts_session_kind_at", "session_id", "kind", "at"),
        # Every commit with a native id reads the newest delegation.spawn facts
        # in its owner/machine/provider scope. Without this the planner walked
        # every session of the provider and sorted the result (22.7 ms for
        # claude on david010 with 290 spawn facts); with it, it reads the
        # newest spawn facts and stops at the limit. The trailing columns are
        # the query's full ORDER BY, so ties on `at` need no sort either.
        Index("ix_session_provider_facts_kind_at", "kind", "at", "source_position", "id"),
        Index("ix_session_provider_facts_source_epoch", "source_epoch"),
    )

    id = Column(Integer, primary_key=True, autoincrement=True)
    session_id = Column(String(36), nullable=False, index=True)
    kind = Column(String(64), nullable=False)
    at = Column(DateTime(timezone=True), nullable=False)
    source_epoch = Column(String(36), nullable=False)
    source_position = Column(BigInteger, nullable=False)
    payload_json = Column(Text, nullable=False)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)


class LegacyMigrationSession(CatalogBase):
    """One resumable proof row per legacy session in a frozen migration run."""

    __tablename__ = "legacy_migration_sessions"

    run_id = Column(String(36), primary_key=True)
    session_id = Column(String(36), primary_key=True)
    state = Column(String(16), nullable=False, server_default=text("'pending'"), index=True)
    source_expected = Column(Integer, nullable=False)
    source_covered = Column(Integer, nullable=False, server_default=text("0"))
    source_missing = Column(Integer, nullable=False, server_default=text("0"))
    media_expected = Column(Integer, nullable=False)
    media_covered = Column(Integer, nullable=False, server_default=text("0"))
    media_missing = Column(Integer, nullable=False, server_default=text("0"))
    output_proof_hash = Column(String(64), nullable=True)
    parity_proof_hash = Column(String(64), nullable=True)
    error_code = Column(String(64), nullable=True)
    error_message = Column(Text, nullable=True)
    attempts = Column(Integer, nullable=False, server_default=text("0"))
    claim_token = Column(String(36), nullable=True, index=True)
    worker_id = Column(String(255), nullable=True)
    lease_expires_at = Column(DateTime(timezone=True), nullable=True, index=True)
    retry_at = Column(DateTime(timezone=True), nullable=True, index=True)
    last_completion_token = Column(String(36), nullable=True)
    last_failure_token = Column(String(36), nullable=True)
    commit_seq = Column(BigInteger, nullable=False)
    created_at = Column(DateTime(timezone=True), nullable=False)
    updated_at = Column(DateTime(timezone=True), nullable=False)
    verified_at = Column(DateTime(timezone=True), nullable=True)

    __table_args__ = (Index("ix_legacy_migration_claim", "run_id", "state", "retry_at", "lease_expires_at", "session_id"),)


class RenderShadowEnvelope(CatalogBase):
    """One envelope's host rebuild compared with the render its laptop shipped.

    The host-normalized-transcripts shadow phase: the Runtime Host rebuilds
    each envelope from stored raw and its capture witness with the engine's
    normalizer, and records whether the result equals the stored laptop render
    (`match`), differs (`mismatch`, with the first difference), cannot be
    rebuilt because the envelope predates capture witnesses (`no_witness`) or
    shipped raw only (`raw_only`), is over the rebuild size limit
    (`too_large`), or failed (`error`). Derived and disposable.
    """

    __tablename__ = "render_shadow_envelopes"
    __table_args__ = (
        Index("ix_render_shadow_envelopes_provider_outcome", "provider", "outcome"),
        Index("ix_render_shadow_envelopes_checked_at", "checked_at"),
    )

    envelope_id = Column(String(64), primary_key=True)
    session_id = Column(String(36), nullable=False, index=True)
    provider = Column(String(64), nullable=False)
    source_epoch = Column(String(36), nullable=False)
    range_start = Column(BigInteger, nullable=False)
    outcome = Column(String(32), nullable=False)
    detail = Column(Text, nullable=True)
    normalizer_revision = Column(String(128), nullable=False)
    elapsed_us = Column(BigInteger, nullable=True)
    checked_at = Column(DateTime(timezone=True), nullable=False)


__all__ = [
    "CatalogBase",
    "FactConflict",
    "FactHead",
    "FactParityDelta",
    "FactReceipt",
    "LegacyMigrationRun",
    "LegacyMigrationSession",
    "MediaObject",
    "ProjectorState",
    "ProjectorStoreBinding",
    "RawObject",
    "RenderGeneration",
    "RenderShadowEnvelope",
    "RenderObject",
    "SessionMediaRef",
    "SessionTombstone",
    "SourceEpoch",
    "StorageSession",
]
