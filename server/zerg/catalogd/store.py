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

# Preserved module-level bindings patched by tests or imported by mixins.
from zerg.catalogd.fact_reducer import _advance_commit_seq as _advance_commit_seq
from zerg.catalogd.fact_reducer import _current_commit_seq as _current_commit_seq
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise as reduce_fact_batch_setwise
from zerg.catalogd.models import StorageSession as StorageSession
from zerg.catalogd.store_mixins._common import _CONSOLE_TURN_FRESHNESS as _CONSOLE_TURN_FRESHNESS
from zerg.catalogd.store_mixins._common import _CONTROL_LEASE_TTL as _CONTROL_LEASE_TTL
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_HEARTBEAT_FIELDS as _MACHINE_HEALTH_HEARTBEAT_FIELDS
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_QUERY_FIELDS as _MACHINE_HEALTH_QUERY_FIELDS
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_RAW_FIELDS as _MACHINE_HEALTH_RAW_FIELDS
from zerg.catalogd.store_mixins._common import _MACHINE_HEALTH_RAW_MAX_BYTES as _MACHINE_HEALTH_RAW_MAX_BYTES
from zerg.catalogd.store_mixins._common import _MAX_PARITY_DELTAS as _MAX_PARITY_DELTAS
from zerg.catalogd.store_mixins._common import _OSS_TRIAL_OWNER_EMAIL as _OSS_TRIAL_OWNER_EMAIL
from zerg.catalogd.store_mixins._common import _RUNTIME_FAILURES_KEPT as _RUNTIME_FAILURES_KEPT
from zerg.catalogd.store_mixins._common import _SHADOW_PARITY_ENV as _SHADOW_PARITY_ENV
from zerg.catalogd.store_mixins._common import _STAGE_TIMER_SLOW_MS as _STAGE_TIMER_SLOW_MS
from zerg.catalogd.store_mixins._common import _TRUTHY_ENV as _TRUTHY_ENV
from zerg.catalogd.store_mixins._common import ACTIVE_PROJECTORS as ACTIVE_PROJECTORS
from zerg.catalogd.store_mixins._common import DEVICE_TOKEN_LIMIT_PER_OWNER as DEVICE_TOKEN_LIMIT_PER_OWNER
from zerg.catalogd.store_mixins._common import KNOWN_PROJECTORS as KNOWN_PROJECTORS
from zerg.catalogd.store_mixins._common import MACHINE_ENROLLMENT_LIMIT as MACHINE_ENROLLMENT_LIMIT
from zerg.catalogd.store_mixins._common import MACHINE_HEALTH_LIMIT as MACHINE_HEALTH_LIMIT
from zerg.catalogd.store_mixins._common import SEARCH_CLAIM_WALK_BACKLOG as SEARCH_CLAIM_WALK_BACKLOG
from zerg.catalogd.store_mixins._common import SEARCH_CLAIM_WALK_RESTART_SECONDS as SEARCH_CLAIM_WALK_RESTART_SECONDS
from zerg.catalogd.store_mixins._common import SEARCH_REPROJECT_SETTLE as SEARCH_REPROJECT_SETTLE
from zerg.catalogd.store_mixins._common import SEMANTIC_PROJECTOR_ID as SEMANTIC_PROJECTOR_ID
from zerg.catalogd.store_mixins._common import SESSION_CONNECTION_LIMIT as SESSION_CONNECTION_LIMIT
from zerg.catalogd.store_mixins._common import SESSION_READ_LIMIT as SESSION_READ_LIMIT
from zerg.catalogd.store_mixins._common import SHADOW_STATE_FACT_HEAD_LIMIT as SHADOW_STATE_FACT_HEAD_LIMIT
from zerg.catalogd.store_mixins._common import SHADOW_STATE_HEALTH_SAMPLE_LIMIT as SHADOW_STATE_HEALTH_SAMPLE_LIMIT
from zerg.catalogd.store_mixins._common import SHADOW_STATE_HEALTH_WINDOW as SHADOW_STATE_HEALTH_WINDOW
from zerg.catalogd.store_mixins._common import SOURCE_RESUME_MAX_SOURCES as SOURCE_RESUME_MAX_SOURCES
from zerg.catalogd.store_mixins._common import STORAGE_SESSION_READ_SCOPES as STORAGE_SESSION_READ_SCOPES
from zerg.catalogd.store_mixins._common import _as_aware_utc as _as_aware_utc
from zerg.catalogd.store_mixins._common import _bounded_pause_projection as _bounded_pause_projection
from zerg.catalogd.store_mixins._common import _canonical_decimal_str as _canonical_decimal_str
from zerg.catalogd.store_mixins._common import _decode_json_object as _decode_json_object
from zerg.catalogd.store_mixins._common import _delegation_payload as _delegation_payload
from zerg.catalogd.store_mixins._common import _encode_datetime as _encode_datetime
from zerg.catalogd.store_mixins._common import _is_oss_trial_owner as _is_oss_trial_owner
from zerg.catalogd.store_mixins._common import _jsonable_catalog_value as _jsonable_catalog_value
from zerg.catalogd.store_mixins._common import _launch_attempt_is_unexpired as _launch_attempt_is_unexpired
from zerg.catalogd.store_mixins._common import _non_negative_int as _non_negative_int
from zerg.catalogd.store_mixins._common import _open_run_holds_live_ownership as _open_run_holds_live_ownership
from zerg.catalogd.store_mixins._common import _parse_iso_utc as _parse_iso_utc
from zerg.catalogd.store_mixins._common import _read_snapshot as _read_snapshot
from zerg.catalogd.store_mixins._common import _resolve_session_owner_id as _resolve_session_owner_id
from zerg.catalogd.store_mixins._common import _retire_orphaned_open_run as _retire_orphaned_open_run
from zerg.catalogd.store_mixins._common import _row_dto as _row_dto
from zerg.catalogd.store_mixins._common import _sanitize_runtime_failure as _sanitize_runtime_failure
from zerg.catalogd.store_mixins._common import _session_explicitly_belongs_to_owner as _session_explicitly_belongs_to_owner
from zerg.catalogd.store_mixins._common import _StageTimer as _StageTimer
from zerg.catalogd.store_mixins._common import _truncate_utf8 as _truncate_utf8
from zerg.catalogd.store_mixins._common import _u64_key as _u64_key
from zerg.catalogd.store_mixins._common import _user_dto as _user_dto
from zerg.catalogd.store_mixins._common import _write_transaction as _write_transaction
from zerg.catalogd.store_mixins._common import runtime_failure_facts as runtime_failure_facts
from zerg.catalogd.store_mixins._common import storage_projectors_for_provider as storage_projectors_for_provider
from zerg.catalogd.store_mixins._console_turns import _WAKE_TRIGGER_LABELS as _WAKE_TRIGGER_LABELS
from zerg.catalogd.store_mixins._console_turns import CONSOLE_TURN_OUTCOME_BY_RUN_TERMINAL as CONSOLE_TURN_OUTCOME_BY_RUN_TERMINAL
from zerg.catalogd.store_mixins._console_turns import CONSOLE_TURN_TERMINAL_STATES as CONSOLE_TURN_TERMINAL_STATES
from zerg.catalogd.store_mixins._console_turns import INVOCATION_CLEANUP_NOTICES as INVOCATION_CLEANUP_NOTICES
from zerg.catalogd.store_mixins._console_turns import _canonical_outbox_value as _canonical_outbox_value
from zerg.catalogd.store_mixins._console_turns import _console_terminal_error as _console_terminal_error
from zerg.catalogd.store_mixins._console_turns import _console_turn_attachments as _console_turn_attachments
from zerg.catalogd.store_mixins._console_turns import _console_turn_dispatch_dto as _console_turn_dispatch_dto
from zerg.catalogd.store_mixins._console_turns import _console_turn_state_is_fresh as _console_turn_state_is_fresh
from zerg.catalogd.store_mixins._console_turns import _console_turns_with_reporting_run as _console_turns_with_reporting_run
from zerg.catalogd.store_mixins._console_turns import _create_console_turn_rows as _create_console_turn_rows
from zerg.catalogd.store_mixins._console_turns import _directed_input_dto as _directed_input_dto
from zerg.catalogd.store_mixins._console_turns import _enqueue_console_wake_turn as _enqueue_console_wake_turn
from zerg.catalogd.store_mixins._console_turns import _input_attachment_dto as _input_attachment_dto
from zerg.catalogd.store_mixins._console_turns import _input_attachment_summaries_by_receipt as _input_attachment_summaries_by_receipt
from zerg.catalogd.store_mixins._console_turns import _input_attachment_summary_dto as _input_attachment_summary_dto
from zerg.catalogd.store_mixins._console_turns import _input_receipt_dto as _input_receipt_dto
from zerg.catalogd.store_mixins._console_turns import _interaction_dto as _interaction_dto
from zerg.catalogd.store_mixins._console_turns import _interaction_id as _interaction_id
from zerg.catalogd.store_mixins._console_turns import _invocation_close_notice as _invocation_close_notice
from zerg.catalogd.store_mixins._console_turns import _json_launch_result as _json_launch_result
from zerg.catalogd.store_mixins._console_turns import _live_console_turn_dto as _live_console_turn_dto
from zerg.catalogd.store_mixins._console_turns import _live_control_session_dto as _live_control_session_dto
from zerg.catalogd.store_mixins._console_turns import _live_thread_source_path as _live_thread_source_path
from zerg.catalogd.store_mixins._console_turns import _receipt_error_code as _receipt_error_code
from zerg.catalogd.store_mixins._console_turns import _record_console_invocation_closed_notice as _record_console_invocation_closed_notice
from zerg.catalogd.store_mixins._console_turns import _RowReceipt as _RowReceipt
from zerg.catalogd.store_mixins._console_turns import _runtime_interaction_dto as _runtime_interaction_dto
from zerg.catalogd.store_mixins._console_turns import _settle_console_turn as _settle_console_turn
from zerg.catalogd.store_mixins._console_turns import _settle_console_turns_from_runtime as _settle_console_turns_from_runtime
from zerg.catalogd.store_mixins._console_turns import _starting_console_turn_dto as _starting_console_turn_dto
from zerg.catalogd.store_mixins._console_turns import _wake_trigger_summary as _wake_trigger_summary
from zerg.catalogd.store_mixins._provider_facts import _COMPACT_DELEGATION_PROVIDER_FACT_LIMITS as _COMPACT_DELEGATION_PROVIDER_FACT_LIMITS
from zerg.catalogd.store_mixins._provider_facts import _DELEGATION_FACT_KINDS as _DELEGATION_FACT_KINDS
from zerg.catalogd.store_mixins._provider_facts import _LATEST_PROVIDER_FACT_LIMITS as _LATEST_PROVIDER_FACT_LIMITS
from zerg.catalogd.store_mixins._provider_facts import _LATEST_PROVIDER_FACTS_SEEK as _LATEST_PROVIDER_FACTS_SEEK
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_CHECKLIST_FACT_LIMIT as _SESSION_READ_CHECKLIST_FACT_LIMIT
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_DELEGATION_FACT_LIMIT as _SESSION_READ_DELEGATION_FACT_LIMIT
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_LATEST_FACT_KINDS as _SESSION_READ_LATEST_FACT_KINDS
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_MEDIA_REF_LIMIT as _SESSION_READ_MEDIA_REF_LIMIT
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_SCHEDULED_FACT_LIMIT as _SESSION_READ_SCHEDULED_FACT_LIMIT
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_TURN_FACT_KINDS as _SESSION_READ_TURN_FACT_KINDS
from zerg.catalogd.store_mixins._provider_facts import _SESSION_READ_TURN_FACT_LIMIT as _SESSION_READ_TURN_FACT_LIMIT
from zerg.catalogd.store_mixins._provider_facts import PERMANENT_FAILURE_RETRY_INTERVAL as PERMANENT_FAILURE_RETRY_INTERVAL
from zerg.catalogd.store_mixins._provider_facts import _apply_delegation_lineage as _apply_delegation_lineage
from zerg.catalogd.store_mixins._provider_facts import _bind_spawn_child as _bind_spawn_child
from zerg.catalogd.store_mixins._provider_facts import _delegation_fact_rows as _delegation_fact_rows
from zerg.catalogd.store_mixins._provider_facts import _delegation_metadata_facts as _delegation_metadata_facts
from zerg.catalogd.store_mixins._provider_facts import _delegation_native_ids as _delegation_native_ids
from zerg.catalogd.store_mixins._provider_facts import _delegation_parent_id as _delegation_parent_id
from zerg.catalogd.store_mixins._provider_facts import _input_receipt_rows as _input_receipt_rows
from zerg.catalogd.store_mixins._provider_facts import _insert_provider_facts as _insert_provider_facts
from zerg.catalogd.store_mixins._provider_facts import _latest_provider_facts_by_session as _latest_provider_facts_by_session
from zerg.catalogd.store_mixins._provider_facts import _provider_alias_values_for_session as _provider_alias_values_for_session
from zerg.catalogd.store_mixins._provider_facts import _provider_fact_dto as _provider_fact_dto
from zerg.catalogd.store_mixins._provider_facts import _provider_fact_rows as _provider_fact_rows
from zerg.catalogd.store_mixins._provider_facts import _session_media_ref_dto as _session_media_ref_dto
from zerg.catalogd.store_mixins._provider_facts import _session_read_media_refs as _session_read_media_refs
from zerg.catalogd.store_mixins._provider_facts import _session_read_provider_facts as _session_read_provider_facts
from zerg.catalogd.store_mixins._provider_facts import _spawn_child_payloads as _spawn_child_payloads
from zerg.catalogd.store_mixins._runtime_delegation import _DELEGATION_COUNT_LIMIT as _DELEGATION_COUNT_LIMIT
from zerg.catalogd.store_mixins._runtime_delegation import _DELEGATION_DEFAULT_FRESHNESS_MS as _DELEGATION_DEFAULT_FRESHNESS_MS
from zerg.catalogd.store_mixins._runtime_delegation import _DELEGATION_KIND_LIMIT as _DELEGATION_KIND_LIMIT
from zerg.catalogd.store_mixins._runtime_delegation import _DELEGATION_TERMINAL_CLOCK_SKEW as _DELEGATION_TERMINAL_CLOCK_SKEW
from zerg.catalogd.store_mixins._runtime_delegation import _LIVE_ACTIVITY_ALL_STATES as _LIVE_ACTIVITY_ALL_STATES
from zerg.catalogd.store_mixins._runtime_delegation import _LIVE_ACTIVITY_RUNNING_STATES as _LIVE_ACTIVITY_RUNNING_STATES
from zerg.catalogd.store_mixins._runtime_delegation import _LIVE_ACTIVITY_WAITING_STATES as _LIVE_ACTIVITY_WAITING_STATES
from zerg.catalogd.store_mixins._runtime_delegation import _STATE_HEAD_FAMILIES as _STATE_HEAD_FAMILIES
from zerg.catalogd.store_mixins._runtime_delegation import _UNFINISHED_SUBAGENT_RUNNING_WINDOW as _UNFINISHED_SUBAGENT_RUNNING_WINDOW
from zerg.catalogd.store_mixins._runtime_delegation import TERMINAL_DELEGATION_STATUSES as TERMINAL_DELEGATION_STATUSES
from zerg.catalogd.store_mixins._runtime_delegation import _attach_delegation_children as _attach_delegation_children
from zerg.catalogd.store_mixins._runtime_delegation import _attach_native_delegation_children as _attach_native_delegation_children
from zerg.catalogd.store_mixins._runtime_delegation import _copy_delegation_item_metadata as _copy_delegation_item_metadata
from zerg.catalogd.store_mixins._runtime_delegation import _delegation_active_summary as _delegation_active_summary
from zerg.catalogd.store_mixins._runtime_delegation import _enrich_subagent_child_stats as _enrich_subagent_child_stats
from zerg.catalogd.store_mixins._runtime_delegation import _extract_activity_head_state as _extract_activity_head_state
from zerg.catalogd.store_mixins._runtime_delegation import _extract_terminal_task_notifications as _extract_terminal_task_notifications
from zerg.catalogd.store_mixins._runtime_delegation import _is_interim_task_notification as _is_interim_task_notification
from zerg.catalogd.store_mixins._runtime_delegation import _item_live_anchor as _item_live_anchor
from zerg.catalogd.store_mixins._runtime_delegation import _lookup_terminal_task_notification as _lookup_terminal_task_notification
from zerg.catalogd.store_mixins._runtime_delegation import _merge_recent_delegation_items as _merge_recent_delegation_items
from zerg.catalogd.store_mixins._runtime_delegation import _merge_registry_lifecycle_heads as _merge_registry_lifecycle_heads
from zerg.catalogd.store_mixins._runtime_delegation import (
    _normalize_task_notification_terminal_status as _normalize_task_notification_terminal_status,
)
from zerg.catalogd.store_mixins._runtime_delegation import _recent_terminal_task_notifications as _recent_terminal_task_notifications
from zerg.catalogd.store_mixins._runtime_delegation import (
    _reconcile_delegation_from_task_notifications as _reconcile_delegation_from_task_notifications,
)
from zerg.catalogd.store_mixins._runtime_delegation import _runtime_activity_facts as _runtime_activity_facts
from zerg.catalogd.store_mixins._runtime_delegation import _runtime_delegation_facts as _runtime_delegation_facts
from zerg.catalogd.store_mixins._runtime_delegation import _runtime_meta_facts as _runtime_meta_facts
from zerg.catalogd.store_mixins._runtime_delegation import _sanitize_runtime_crons as _sanitize_runtime_crons
from zerg.catalogd.store_mixins._runtime_delegation import _sanitize_runtime_usage as _sanitize_runtime_usage
from zerg.catalogd.store_mixins._runtime_delegation import _subagent_native_variants as _subagent_native_variants
from zerg.catalogd.store_mixins._runtime_delegation import _terminal_delegation_record as _terminal_delegation_record
from zerg.catalogd.store_mixins._session_facts import _CARD_FIELDS as _CARD_FIELDS
from zerg.catalogd.store_mixins._session_facts import _CARD_TEXT_LIMITS as _CARD_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _CATALOG_FIELDS as _CATALOG_FIELDS
from zerg.catalogd.store_mixins._session_facts import _CATALOG_TEXT_LIMITS as _CATALOG_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _CONNECTION_FIELDS as _CONNECTION_FIELDS
from zerg.catalogd.store_mixins._session_facts import _CONNECTION_TEXT_LIMITS as _CONNECTION_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _CONTROL_LEASE_FIELDS as _CONTROL_LEASE_FIELDS
from zerg.catalogd.store_mixins._session_facts import _CONTROL_LEASE_TEXT_LIMITS as _CONTROL_LEASE_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _LIVE_PREVIEW_FIELDS as _LIVE_PREVIEW_FIELDS
from zerg.catalogd.store_mixins._session_facts import _LIVE_PREVIEW_TEXT_LIMITS as _LIVE_PREVIEW_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _MAX_CONTINUATION_CHAIN_DEPTH as _MAX_CONTINUATION_CHAIN_DEPTH
from zerg.catalogd.store_mixins._session_facts import _READINESS_FIELDS as _READINESS_FIELDS
from zerg.catalogd.store_mixins._session_facts import _RUN_FIELDS as _RUN_FIELDS
from zerg.catalogd.store_mixins._session_facts import _RUN_TEXT_LIMITS as _RUN_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _RUNTIME_FIELDS as _RUNTIME_FIELDS
from zerg.catalogd.store_mixins._session_facts import _RUNTIME_TEXT_LIMITS as _RUNTIME_TEXT_LIMITS
from zerg.catalogd.store_mixins._session_facts import _STORAGE_CATALOG_FALLBACK_FIELDS as _STORAGE_CATALOG_FALLBACK_FIELDS
from zerg.catalogd.store_mixins._session_facts import _STORAGE_CATALOG_OVERLAY_FIELDS as _STORAGE_CATALOG_OVERLAY_FIELDS
from zerg.catalogd.store_mixins._session_facts import _THREAD_FIELDS as _THREAD_FIELDS
from zerg.catalogd.store_mixins._session_facts import _assemble_session_facts as _assemble_session_facts
from zerg.catalogd.store_mixins._session_facts import _bounded_connections as _bounded_connections
from zerg.catalogd.store_mixins._session_facts import _heartbeat_request_sha256 as _heartbeat_request_sha256
from zerg.catalogd.store_mixins._session_facts import _legacy_migration_run_dto as _legacy_migration_run_dto
from zerg.catalogd.store_mixins._session_facts import _legacy_migration_summary as _legacy_migration_summary
from zerg.catalogd.store_mixins._session_facts import _live_control_grant_payload as _live_control_grant_payload
from zerg.catalogd.store_mixins._session_facts import _machine_health_heartbeat_dto as _machine_health_heartbeat_dto
from zerg.catalogd.store_mixins._session_facts import _machine_is_automation as _machine_is_automation
from zerg.catalogd.store_mixins._session_facts import _merge_storage_catalog_row as _merge_storage_catalog_row
from zerg.catalogd.store_mixins._session_facts import _raw_transcript_heads as _raw_transcript_heads
from zerg.catalogd.store_mixins._session_facts import _raw_transcript_heads_statement as _raw_transcript_heads_statement
from zerg.catalogd.store_mixins._session_facts import _resolve_continuation_lineages as _resolve_continuation_lineages
from zerg.catalogd.store_mixins._session_facts import _runtime_dto as _runtime_dto
from zerg.catalogd.store_mixins._session_facts import _session_fact_statements as _session_fact_statements
from zerg.catalogd.store_mixins._session_facts import _storage_card_compat_row as _storage_card_compat_row
from zerg.catalogd.store_mixins._session_facts import _storage_catalog_compat_row as _storage_catalog_compat_row
from zerg.catalogd.store_mixins._session_facts import _stored_live_control_grant_matches as _stored_live_control_grant_matches
from zerg.catalogd.store_mixins._shadow_reducer import PreparedHeartbeatEvidence as PreparedHeartbeatEvidence
from zerg.catalogd.store_mixins._shadow_reducer import _apply_exact_run_terminal_evidence as _apply_exact_run_terminal_evidence
from zerg.catalogd.store_mixins._shadow_reducer import _apply_shadow_parity as _apply_shadow_parity
from zerg.catalogd.store_mixins._shadow_reducer import _apply_shadow_reducer as _apply_shadow_reducer
from zerg.catalogd.store_mixins._shadow_reducer import _bind_control_evidence_identities as _bind_control_evidence_identities
from zerg.catalogd.store_mixins._shadow_reducer import _normalized_parity_axis as _normalized_parity_axis
from zerg.catalogd.store_mixins._shadow_reducer import _prepared_facts as _prepared_facts
from zerg.catalogd.store_mixins._shadow_reducer import _prune_shadow_parity_deltas as _prune_shadow_parity_deltas
from zerg.catalogd.store_mixins._shadow_reducer import _record_shadow_parity_delta as _record_shadow_parity_delta
from zerg.catalogd.store_mixins._shadow_reducer import _shadow_facts_from_heartbeat as _shadow_facts_from_heartbeat
from zerg.catalogd.store_mixins._shadow_reducer import prepare_heartbeat_evidence as prepare_heartbeat_evidence
from zerg.catalogd.store_mixins._storage_render import _NEWEST_SCOPED_SPAWN_FACTS as _NEWEST_SCOPED_SPAWN_FACTS
from zerg.catalogd.store_mixins._storage_render import _ORPHAN_SCOPE as _ORPHAN_SCOPE
from zerg.catalogd.store_mixins._storage_render import _ORPHANS_BY_PARENT_NATIVE_ID as _ORPHANS_BY_PARENT_NATIVE_ID
from zerg.catalogd.store_mixins._storage_render import _ORPHANS_BY_PARENT_SOURCE as _ORPHANS_BY_PARENT_SOURCE
from zerg.catalogd.store_mixins._storage_render import _PROJECTOR_REPAIR_BATCH as _PROJECTOR_REPAIR_BATCH
from zerg.catalogd.store_mixins._storage_render import _PROJECTOR_ROWS_BY_CLAIM_TOKEN as _PROJECTOR_ROWS_BY_CLAIM_TOKEN
from zerg.catalogd.store_mixins._storage_render import _PROJECTOR_SCAN_CHUNK as _PROJECTOR_SCAN_CHUNK
from zerg.catalogd.store_mixins._storage_render import _PROJECTOR_STATE_SELECT_LIST as _PROJECTOR_STATE_SELECT_LIST
from zerg.catalogd.store_mixins._storage_render import _RETIRED_SESSIONS_AMONG as _RETIRED_SESSIONS_AMONG
from zerg.catalogd.store_mixins._storage_render import _SEARCH_CLAIM_NEWEST_FIRST_WALK as _SEARCH_CLAIM_NEWEST_FIRST_WALK
from zerg.catalogd.store_mixins._storage_render import _SESSIONS_BY_NATIVE_ALIAS as _SESSIONS_BY_NATIVE_ALIAS
from zerg.catalogd.store_mixins._storage_render import _SESSIONS_BY_NATIVE_ID as _SESSIONS_BY_NATIVE_ID
from zerg.catalogd.store_mixins._storage_render import _SESSIONS_BY_SOURCE_ID as _SESSIONS_BY_SOURCE_ID
from zerg.catalogd.store_mixins._storage_render import MAX_TITLE_ATTEMPTS as MAX_TITLE_ATTEMPTS
from zerg.catalogd.store_mixins._storage_render import RETRYABLE_TITLE_ROW_ERRORS as RETRYABLE_TITLE_ROW_ERRORS
from zerg.catalogd.store_mixins._storage_render import TITLE_BACKLOG_DEGRADED_AFTER as TITLE_BACKLOG_DEGRADED_AFTER
from zerg.catalogd.store_mixins._storage_render import (
    TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY as TITLE_DEPENDENCY_AVAILABILITY_PROBE_DELAY,
)
from zerg.catalogd.store_mixins._storage_render import TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION as TITLE_DEPENDENCY_LEGACY_REPAIR_VERSION
from zerg.catalogd.store_mixins._storage_render import TITLE_DEPENDENCY_PROBE_DELAY as TITLE_DEPENDENCY_PROBE_DELAY
from zerg.catalogd.store_mixins._storage_render import TITLE_DEPENDENCY_USE_CASE as TITLE_DEPENDENCY_USE_CASE
from zerg.catalogd.store_mixins._storage_render import TITLE_ROW_TRANSIENT_RETRY_DELAY as TITLE_ROW_TRANSIENT_RETRY_DELAY
from zerg.catalogd.store_mixins._storage_render import ProjectorRepairPlan as ProjectorRepairPlan
from zerg.catalogd.store_mixins._storage_render import _active_session_ids as _active_session_ids
from zerg.catalogd.store_mixins._storage_render import _advance_transcript_revision as _advance_transcript_revision
from zerg.catalogd.store_mixins._storage_render import _bind_orphan_subagents_to_parent as _bind_orphan_subagents_to_parent
from zerg.catalogd.store_mixins._storage_render import _delete_bounded_live_session_state as _delete_bounded_live_session_state
from zerg.catalogd.store_mixins._storage_render import _fold_generation_turn_state as _fold_generation_turn_state
from zerg.catalogd.store_mixins._storage_render import _generation_covers as _generation_covers
from zerg.catalogd.store_mixins._storage_render import _legacy_title_dependency_failure_clause as _legacy_title_dependency_failure_clause
from zerg.catalogd.store_mixins._storage_render import _maximum_order_key as _maximum_order_key
from zerg.catalogd.store_mixins._storage_render import _media_object_dto as _media_object_dto
from zerg.catalogd.store_mixins._storage_render import _media_ref_dto as _media_ref_dto
from zerg.catalogd.store_mixins._storage_render import _minimum_order_key as _minimum_order_key
from zerg.catalogd.store_mixins._storage_render import _normalized_parent_source_id as _normalized_parent_source_id
from zerg.catalogd.store_mixins._storage_render import _opaque_source_ids_for_path as _opaque_source_ids_for_path
from zerg.catalogd.store_mixins._storage_render import _projector_repair_predicates as _projector_repair_predicates
from zerg.catalogd.store_mixins._storage_render import _projector_state_dto as _projector_state_dto
from zerg.catalogd.store_mixins._storage_render import _promote_generation_if_covering as _promote_generation_if_covering
from zerg.catalogd.store_mixins._storage_render import _raw_object_manifest_dto as _raw_object_manifest_dto
from zerg.catalogd.store_mixins._storage_render import _raw_object_matches as _raw_object_matches
from zerg.catalogd.store_mixins._storage_render import _raw_object_receipt as _raw_object_receipt
from zerg.catalogd.store_mixins._storage_render import _recompute_render_generation_projection as _recompute_render_generation_projection
from zerg.catalogd.store_mixins._storage_render import _render_generation_dto as _render_generation_dto
from zerg.catalogd.store_mixins._storage_render import _render_object_manifest_dto as _render_object_manifest_dto
from zerg.catalogd.store_mixins._storage_render import _render_order_columns as _render_order_columns
from zerg.catalogd.store_mixins._storage_render import (
    _resolve_session_id_by_provider_session_id as _resolve_session_id_by_provider_session_id,
)
from zerg.catalogd.store_mixins._storage_render import _resolve_session_id_by_source_id as _resolve_session_id_by_source_id
from zerg.catalogd.store_mixins._storage_render import _resolve_session_id_by_source_path as _resolve_session_id_by_source_path
from zerg.catalogd.store_mixins._storage_render import _retryable_title_row_failure_clause as _retryable_title_row_failure_clause
from zerg.catalogd.store_mixins._storage_render import _runtime_dependency_dto as _runtime_dependency_dto
from zerg.catalogd.store_mixins._storage_render import _semantic_title_needs_reset as _semantic_title_needs_reset
from zerg.catalogd.store_mixins._storage_render import _session_keeps_published_render as _session_keeps_published_render
from zerg.catalogd.store_mixins._storage_render import _source_epoch_conflict as _source_epoch_conflict
from zerg.catalogd.store_mixins._storage_render import _source_epoch_dto as _source_epoch_dto
from zerg.catalogd.store_mixins._storage_render import _storage_session_dto as _storage_session_dto
from zerg.catalogd.store_mixins._storage_render import _storage_title_candidate_clause as _storage_title_candidate_clause
from zerg.catalogd.store_mixins._storage_render import _storage_title_obligation_clause as _storage_title_obligation_clause
from zerg.catalogd.store_mixins._storage_render import _title_anchor_replaceable as _title_anchor_replaceable
from zerg.catalogd.store_mixins._storage_render import _title_anchor_replaceable_clause as _title_anchor_replaceable_clause
from zerg.catalogd.store_mixins._storage_render import _title_auth_failure_clause as _title_auth_failure_clause
from zerg.catalogd.store_mixins._storage_render import _title_availability_failure_clause as _title_availability_failure_clause
from zerg.catalogd.store_mixins._storage_render import _without_retired_sessions as _without_retired_sessions
from zerg.catalogd.store_mixins._storage_render import adopt_orphan_subagents_once as adopt_orphan_subagents_once
from zerg.catalogd.store_mixins._storage_render import (
    release_human_roots_from_worker_flag_once as release_human_roots_from_worker_flag_once,
)
from zerg.catalogd.store_mixins._timeline_visibility import _MACHINE_ACTIVITY_TOP_PROJECTS as _MACHINE_ACTIVITY_TOP_PROJECTS
from zerg.catalogd.store_mixins._timeline_visibility import _activity_utc as _activity_utc
from zerg.catalogd.store_mixins._timeline_visibility import _attached_terminal_is_live as _attached_terminal_is_live
from zerg.catalogd.store_mixins._timeline_visibility import _console_session_is_desk_open as _console_session_is_desk_open
from zerg.catalogd.store_mixins._timeline_visibility import _console_turn_is_in_flight as _console_turn_is_in_flight
from zerg.catalogd.store_mixins._timeline_visibility import _delegated_work_is_pending as _delegated_work_is_pending
from zerg.catalogd.store_mixins._timeline_visibility import _empty_human_helm_failed as _empty_human_helm_failed
from zerg.catalogd.store_mixins._timeline_visibility import _empty_human_helm_is_open as _empty_human_helm_is_open
from zerg.catalogd.store_mixins._timeline_visibility import _empty_human_helm_is_shown as _empty_human_helm_is_shown
from zerg.catalogd.store_mixins._timeline_visibility import _has_durable_timeline_content as _has_durable_timeline_content
from zerg.catalogd.store_mixins._timeline_visibility import _pending_interaction_is_open as _pending_interaction_is_open
from zerg.catalogd.store_mixins._timeline_visibility import _run_bound_activity_is_live as _run_bound_activity_is_live
from zerg.catalogd.store_mixins._timeline_visibility import _sent_console_session_is_shown as _sent_console_session_is_shown
from zerg.catalogd.store_mixins._timeline_visibility import _summarize_machine_activity_rows as _summarize_machine_activity_rows
from zerg.catalogd.store_mixins._timeline_visibility import _timeline_current_work_is_open as _timeline_current_work_is_open
from zerg.catalogd.store_mixins._timeline_visibility import _timeline_possibly_open_session_ids as _timeline_possibly_open_session_ids
from zerg.models.live_store import LiveArchiveOutbox

__all__ = ["CatalogStore", "DEVICE_TOKEN_LIMIT_PER_OWNER"]

# The mixins import this module's helpers, so they load after them.
from zerg.catalogd.store_mixins.accounts import AccountsMixin  # noqa: E402
from zerg.catalogd.store_mixins.ingest import IngestMixin  # noqa: E402
from zerg.catalogd.store_mixins.inputs import InputsMixin  # noqa: E402
from zerg.catalogd.store_mixins.interactions import InteractionsMixin  # noqa: E402
from zerg.catalogd.store_mixins.launch import LaunchMixin  # noqa: E402
from zerg.catalogd.store_mixins.legacy import LegacyMigrationMixin  # noqa: E402
from zerg.catalogd.store_mixins.machines import MachinesMixin  # noqa: E402
from zerg.catalogd.store_mixins.projectors import ProjectorsMixin  # noqa: E402
from zerg.catalogd.store_mixins.render_shadow import RenderShadowMixin  # noqa: E402
from zerg.catalogd.store_mixins.sessions import SessionsMixin  # noqa: E402
from zerg.catalogd.store_mixins.storage import StorageMixin  # noqa: E402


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
        self._shadow_parity_delta_count = None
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
        self._shadow_parity_delta_count: int | None = None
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
