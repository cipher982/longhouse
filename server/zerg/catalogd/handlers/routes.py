"""RPC method routing table for catalogd."""

from __future__ import annotations

import dataclasses
from typing import Any


@dataclasses.dataclass(frozen=True)
class _Route:
    handler: str
    params: frozenset[str] | None = None
    invalid_message: str | None = None
    kwargs: tuple[tuple[str, Any], ...] = ()


# Methods _dispatch answers itself after the table (writer admission and
# catalog metadata).
CATALOGD_INLINE_METHODS = frozenset(
    {
        "writer.admission.close.v2",
        "writer.admission.open.v2",
        "writer.admission.activation.read.v2",
        "writer.admission.activation.record.v2",
        "ping.v2",
        "schema.v2",
    }
)


# RPC method -> handler. A route that declares ``params`` has its exact
# key set checked here, before the handler runs, with the handler's
# historical message; ``None`` means the handler validates its own keys.
CATALOGD_ROUTES: dict[str, _Route] = {
    "auth.device.validate.v2": _Route("_authenticate_device", frozenset({"token_hash"}), "auth.device.validate.v2 requires token_hash"),
    "auth.device.resolve.v2": _Route(
        "_resolve_device",
        frozenset({"token_hash", "touch_interval_seconds", "touch_last_used"}),
        "auth.device.resolve.v2 requires token_hash, touch_last_used, and touch_interval_seconds",
    ),
    "auth.device.create.v2": _Route(
        "_create_device",
        frozenset({"device_id", "owner_id", "token_hash", "token_id"}),
        "auth.device.create.v2 requires owner_id, token_id, device_id, and token_hash",
    ),
    "auth.device.list.v2": _Route(
        "_list_devices", frozenset({"include_revoked", "owner_id"}), "auth.device.list.v2 requires owner_id and include_revoked"
    ),
    "auth.device.revoke.v2": _Route(
        "_revoke_device", frozenset({"owner_id", "token_id"}), "auth.device.revoke.v2 requires owner_id and token_id"
    ),
    "auth.user.get.v2": _Route(
        "_get_user", frozenset({"touch_last_login", "user_id"}), "auth.user.get.v2 requires user_id and touch_last_login"
    ),
    "auth.owner.get.v2": _Route("_get_active_owner", frozenset(), "auth.owner.get.v2 accepts no parameters"),
    "auth.single_tenant.ensure.v2": _Route(
        "_ensure_single_tenant_owner",
        frozenset({"email", "provider", "provider_user_id"}),
        "auth.single_tenant.ensure.v2 has invalid parameters",
    ),
    "auth.user.get_cp.v2": _Route(
        "_get_cp_user",
        frozenset({"avatar_url", "cp_user_id", "display_name", "email", "email_verified"}),
        "auth.user.get_cp.v2 requires cp_user_id, email, email_verified, display_name, and avatar_url",
    ),
    "auth.user.resolve_cp.v2": _Route(
        "_resolve_cp_user",
        frozenset({"avatar_url", "cp_user_id", "display_name", "email", "email_verified"}),
        "auth.user.resolve_cp.v2 requires cp_user_id, email, email_verified, display_name, and avatar_url",
    ),
    "auth.user.resolve_local.v2": _Route(
        "_resolve_local_user",
        frozenset({"adopt_existing", "email", "max_users", "promote_role", "provider", "provider_user_id", "require_email_match", "role"}),
        "auth.user.resolve_local.v2 has invalid parameters",
    ),
    "auth.user.update.v2": _Route(
        "_update_user",
        frozenset({"avatar_url", "display_name", "prefs", "update_mask", "user_id"}),
        "auth.user.update.v2 has invalid parameters",
    ),
    "auth.refresh.create.v2": _Route(
        "_create_refresh",
        frozenset({"absolute_expires_at", "created_at", "family_id", "idle_expires_at", "parent_id", "token_hash", "user_id"}),
        "auth.refresh.create.v2 has invalid parameters",
    ),
    "auth.refresh.rotate.v2": _Route(
        "_rotate_refresh",
        frozenset({"idle_expires_at", "next_token_hash", "now", "reuse_grace_seconds", "token_hash"}),
        "auth.refresh.rotate.v2 has invalid parameters",
    ),
    "auth.refresh.revoke_family.v2": _Route("_revoke_refresh_family"),
    "machine.heartbeat.apply.v2": _Route("_apply_machine_heartbeat"),
    "notification.presence.upsert.v2": _Route(
        "_upsert_notification_presence",
        frozenset({"client_id", "client_type", "observed_at", "owner_id", "route", "session_id", "visible"}),
        "notification.presence.upsert.v2 has invalid parameters",
    ),
    "notification.presence.visible.read.v2": _Route(
        "_read_visible_notification_presence",
        frozenset({"owner_id", "threshold"}),
        "notification.presence.visible.read.v2 has invalid parameters",
    ),
    "machine.presence.policy.v2": _Route(
        "_read_machine_presence_policy", frozenset({"owner_id"}), "machine.presence.policy.v2 requires owner_id"
    ),
    "machine.presence.upsert.v2": _Route(
        "_upsert_machine_presence",
        frozenset({"device_id", "idle_seconds", "measured_at", "owner_id", "received_at", "source", "state"}),
        "machine.presence.upsert.v2 has invalid parameters",
    ),
    "machine.sleeps.record.v2": _Route(
        "_record_machine_sleeps",
        frozenset({"device_id", "owner_id", "received_at", "sleeps"}),
        "machine.sleeps.record.v2 has invalid parameters",
    ),
    "machine.sleeps.read.v2": _Route(
        "_read_machine_sleeps",
        frozenset({"device_id", "limit", "owner_id", "since"}),
        "machine.sleeps.read.v2 has invalid parameters",
    ),
    "notification.apns.device.upsert.v2": _Route(
        "_upsert_apns_device",
        frozenset({"app_build_id", "device_token", "observed_at", "owner_id", "platform", "push_environment", "registration_id"}),
        "notification.apns.device.upsert.v2 has invalid parameters",
    ),
    "notification.apns.live_activity.upsert.v2": _Route(
        "_upsert_apns_live_activity",
        frozenset(
            {
                "activity_id",
                "app_build_id",
                "observed_at",
                "owner_id",
                "push_environment",
                "push_token",
                "registration_id",
                "session_id",
            }
        ),
        "notification.apns.live_activity.upsert.v2 has invalid parameters",
    ),
    "notification.apns.live_activity.end.v2": _Route(
        "_end_apns_live_activity",
        frozenset({"activity_id", "ended_at", "owner_id"}),
        "notification.apns.live_activity.end.v2 has invalid parameters",
    ),
    "directed_input.create.v2": _Route(
        "_create_directed_input",
        frozenset({"client_request_id", "created_at", "owner_id", "reply_to_id", "source_session_id", "target_session_id", "text"}),
        "directed_input.create.v2 has invalid parameters",
    ),
    "directed_input.link_receipt.v2": _Route(
        "_link_directed_input_receipt",
        frozenset({"directed_input_id", "input_receipt_id", "observed_at", "owner_id"}),
        "directed_input.link_receipt.v2 has invalid parameters",
    ),
    "directed_input.list.v2": _Route(
        "_list_directed_inputs",
        frozenset({"after_id", "direction", "limit", "owner_id", "session_id"}),
        "directed_input.list.v2 has invalid parameters",
    ),
    "directed_input.read.v2": _Route(
        "_read_directed_input", frozenset({"directed_input_id", "owner_id"}), "directed_input.read.v2 has invalid parameters"
    ),
    "session.runtime.apply.v2": _Route("_apply_session_runtime", frozenset({"events"}), "session.runtime.apply.v2 has invalid parameters"),
    "control.command_result.apply.v2": _Route(
        "_apply_control_command_result",
        frozenset({"device_id", "message", "owner_id"}),
        "control.command_result.apply.v2 has invalid parameters",
    ),
    "control.grant.read.v2": _Route(
        "_read_control_grant",
        frozenset({"capability", "device_id", "provider", "session_id"}),
        "control.grant.read.v2 has invalid parameters",
    ),
    "control.command.prepare.v2": _Route(
        "_prepare_control_command",
        frozenset(
            {
                "capability",
                "command_id",
                "command_type",
                "device_id",
                "operation_id",
                "owner_id",
                "provider",
                "request_payload",
                "session_id",
                "timeout_secs",
            }
        ),
        "control.command.prepare.v2 has invalid parameters",
    ),
    "control.operation.finish.v2": _Route(
        "_finish_control_operation",
        frozenset({"error", "operation_id", "result", "status"}),
        "control.operation.finish.v2 has invalid parameters",
    ),
    "session.console.create.v2": _Route("_create_console_session"),
    "session.branch.create.v2": _Route("_create_branch_session"),
    "session.continuation.create.v2": _Route("_create_continuation_session"),
    "session.continuation.lookup.v2": _Route("_lookup_continuation_session"),
    "session.continuation.fallback_brief.v2": _Route("_fallback_continuation_to_brief"),
    "session.console.turn.enqueue.v2": _Route("_enqueue_console_turn"),
    "session.console.turn.current.v2": _Route("_read_current_console_turn"),
    "session.console.turn.starting_for_device.v2": _Route(
        "_list_starting_console_turns_for_device",
        frozenset({"device_id", "owner_id"}),
        "session.console.turn.starting_for_device.v2 requires owner_id and device_id",
    ),
    "session.console.turn.update.v2": _Route("_update_console_turn"),
    "session.launch.local.create.v2": _Route(
        "_create_local_launch", frozenset({"launch"}), "session.launch.local.create.v2 requires launch"
    ),
    "session.launch.local.resume.v2": _Route(
        "_resume_local_launch", frozenset({"resume"}), "session.launch.local.resume.v2 requires resume"
    ),
    "session.launch.local.finish.v2": _Route(
        "_finish_local_launch", frozenset({"outcome"}), "session.launch.local.finish.v2 requires outcome"
    ),
    "catalogd.session.reclassify_origin.v2": _Route(
        "_reclassify_session_origin",
        None,
        "catalogd.session.reclassify_origin.v2 has invalid parameters",
    ),
    "catalogd.device.automation.set.v2": _Route(
        "_set_device_automation",
        frozenset({"automation", "device_id", "observed_at", "owner_id"}),
        "catalogd.device.automation.set.v2 has invalid parameters",
    ),
    "catalogd.session.reconcile_visibility.v2": _Route(
        "_reconcile_session_visibility",
        frozenset({"observed_at", "session_id", "system_hidden"}),
        "catalogd.session.reconcile_visibility.v2 has invalid parameters",
    ),
    "catalogd.session.reconcile_visibility_all.v2": _Route(
        "_reconcile_all_session_visibility",
        frozenset({"apply", "observed_at"}),
        "catalogd.session.reconcile_visibility_all.v2 has invalid parameters",
    ),
    "session.repair.codex_launch_visibility.v2": _Route(
        "_repair_codex_launch_visibility",
        frozenset({"dry_run", "expected_fingerprint", "session_id"}),
        "session.repair.codex_launch_visibility.v2 has invalid parameters",
    ),
    "interaction.register.v2": _Route("_register_interaction", frozenset({"interaction"}), "interaction.register.v2 requires interaction"),
    "interaction.list.v2": _Route(
        "_list_interactions", frozenset({"limit", "session_id", "status"}), "interaction.list.v2 has invalid parameters"
    ),
    "interaction.resolve.v2": _Route(
        "_resolve_interaction",
        frozenset({"interaction_id", "resolved_at", "response_payload", "response_text", "session_id", "status"}),
        "interaction.resolve.v2 has invalid parameters",
    ),
    "interaction.expire_due.v2": _Route("_expire_due_interactions"),
    "interaction.repair.expire.v2": _Route(
        "_repair_expire_interaction",
        frozenset({"dry_run", "expected_reply_transport", "expected_source", "expected_updated_at", "interaction_id", "now", "session_id"}),
        "interaction.repair.expire.v2 has invalid parameters",
    ),
    "interaction.decision.read.v2": _Route(
        "_read_interaction_decision",
        frozenset({"interaction_id", "request_key", "session_id"}),
        "interaction.decision.read.v2 has invalid parameters",
    ),
    "session.input.queued.list.v2": _Route(
        "_list_queued_input_sessions", frozenset({"limit"}), "session.input.queued.list.v2 requires limit"
    ),
    "session.input.sweep_stale.v2": _Route(
        "_sweep_stale_delivering_inputs", frozenset({"limit"}), "session.input.sweep_stale.v2 requires limit"
    ),
    "session.input.claim.v2": _Route(
        "_claim_queued_input", frozenset({"delivery_request_id", "session_id"}), "session.input.claim.v2 has invalid parameters"
    ),
    "session.input.activity.read.v2": _Route(
        "_read_session_input_activity",
        frozenset({"owner_id", "session_id"}),
        "session.input.activity.read.v2 requires session_id and owner_id",
    ),
    "session.input.finish.v2": _Route(
        "_finish_queued_input",
        frozenset({"delivery_request_id", "durable_event_id", "error", "receipt_id", "status"}),
        "session.input.finish.v2 has invalid parameters",
    ),
    "session.input.attachment.create.v2": _Route(
        "_create_input_attachment",
        frozenset({"allow_unbound", "attachment"}),
        "session.input.attachment.create.v2 requires attachment and allow_unbound",
    ),
    "session.input.attachment.delete.v2": _Route(
        "_delete_input_attachments",
        frozenset({"input_receipt_id", "owner_id", "session_id"}),
        "session.input.attachment.delete.v2 has invalid parameters",
    ),
    "session.input.attachment.list.v2": _Route(
        "_list_input_attachments",
        frozenset({"input_receipt_id", "owner_id", "session_id"}),
        "session.input.attachment.list.v2 has invalid parameters",
    ),
    "session.input.attachment.read.v2": _Route(
        "_read_input_attachment",
        frozenset({"attachment_id", "input_receipt_id", "owner_id", "session_id"}),
        "session.input.attachment.read.v2 has invalid parameters",
    ),
    "session.input.receipt.upsert.v2": _Route(
        "_upsert_input_receipt", frozenset({"receipt"}), "session.input.receipt.upsert.v2 requires receipt"
    ),
    "session.input.receipt.read.v2": _Route(
        "_read_input_receipt",
        frozenset({"client_request_id", "owner_id", "session_id"}),
        "session.input.receipt.read.v2 has invalid parameters",
    ),
    "session.input.recent.list.v2": _Route("_list_recent_input_receipts"),
    "session.input.receipts.list.v2": _Route("_list_session_input_receipts"),
    "session.input.export.list.v2": _Route(
        "_export_session_inputs",
        frozenset({"owner_id", "session_id", "after", "limit"}),
        "session.input.export.list.v2 has invalid parameters",
    ),
    "session.provider_facts.list.v2": _Route("_list_session_provider_facts"),
    "session.provider_facts.insert.v2": _Route("_insert_session_provider_facts"),
    "storage.session.rebuild_inputs.v2": _Route(
        "_read_render_rebuild_inputs", frozenset({"session_id"}), "storage.session.rebuild_inputs.v2 requires session_id"
    ),
    "storage.session.rebuild_inputs.page.v2": _Route(
        "_read_render_rebuild_page",
        frozenset({"session_id", "section", "after", "limit"}),
        "storage.session.rebuild_inputs.page.v2 requires session_id, section, after and limit",
    ),
    "render.shadow.candidates.v2": _Route(
        "_list_render_shadow_candidates", frozenset({"limit", "revision"}), "render.shadow.candidates.v2 requires limit and revision"
    ),
    "render.shadow.record.v2": _Route("_record_render_shadow", frozenset({"results"}), "render.shadow.record.v2 requires results"),
    "render.shadow.summary.v2": _Route("_render_shadow_summary", frozenset(), "render.shadow.summary.v2 accepts no parameters"),
    "storage.session.transcript_chunks.read.v2": _Route(
        "_read_transcript_chunks", frozenset({"session_id"}), "storage.session.transcript_chunks.read.v2 requires session_id"
    ),
    "storage.session.transcript_chunks.select.v2": _Route("_select_transcript_chunks"),
    "storage.session.transcript_chunks.window.v2": _Route(
        "_window_transcript_chunks",
        frozenset({"session_id", "before", "min_rows", "since", "max_chunks"}),
        "storage.session.transcript_chunks.window.v2 requires session_id, before, min_rows, since and max_chunks",
    ),
    "storage.session.transcript_chunks.unmaterialized.v2": _Route(
        "_list_unmaterialized_transcripts",
        frozenset({"before", "limit"}),
        "storage.session.transcript_chunks.unmaterialized.v2 requires before and limit",
    ),
    "storage.session.transcript_chunks.known.batch.v2": _Route(
        "_transcript_chunks_known_batch",
        frozenset({"object_hashes"}),
        "storage.session.transcript_chunks.known.batch.v2 requires object_hashes",
    ),
    "storage.session.transcript_chunks.write.v2": _Route(
        "_write_transcript_chunks",
        frozenset({"session_id", "base_revision", "delete_chunk_ids", "chunks"}),
        "storage.session.transcript_chunks.write.v2 requires session_id, base_revision, delete_chunk_ids and chunks",
    ),
    "storage.render.host_commit.v2": _Route(
        "_commit_host_render_objects",
        frozenset({"session_id", "generation_id", "parser_revision", "ordering_revision", "objects", "promote"}),
        "storage.render.host_commit.v2 has invalid parameters",
    ),
    "session.input.link_events.v2": _Route("_link_input_receipts_to_events"),
    "session.input.cancel.v2": _Route(
        "_cancel_input_receipt", frozenset({"receipt_id", "session_id"}), "session.input.cancel.v2 has invalid parameters"
    ),
    "session.input.steer.withdraw.v2": _Route(
        "_withdraw_refused_steer_receipt",
        frozenset({"delivery_request_id", "receipt_id", "session_id"}),
        "session.input.steer.withdraw.v2 has invalid parameters",
    ),
    "session.timeline.list.v2": _Route("_list_session_timeline"),
    "session.titles.search.v2": _Route("_search_session_titles"),
    "session.read.v2": _Route("_read_session"),
    "session.shadow_state.read.v2": _Route(
        "_read_shadow_session_state",
        frozenset({"owner_id", "session_id"}),
        "session.shadow_state.read.v2 requires session_id and owner_id",
    ),
    "session.shadow_state.read.batch.v2": _Route(
        "_read_shadow_sessions_state",
        frozenset({"owner_id", "session_ids"}),
        "session.shadow_state.read.batch.v2 requires session_ids and owner_id",
    ),
    "session.shadow_state.health.v2": _Route(
        "_read_shadow_session_state_health", frozenset({"owner_id"}), "session.shadow_state.health.v2 requires owner_id"
    ),
    "session.read.batch.v2": _Route("_read_sessions"),
    "session.preferences.update.v2": _Route("_update_session_preferences"),
    "session.active.list.v2": _Route(
        "_list_active_sessions", frozenset({"days_back", "limit", "observed_at"}), "session.active.list.v2 has invalid parameters"
    ),
    "deployment.read_consistency.v2": _Route(
        "_read_cutover_consistency", frozenset({"observed_at"}), "deployment.read_consistency.v2 requires observed_at"
    ),
    "session.prefix.resolve.v2": _Route(
        "_resolve_session_prefix", frozenset({"owner_id", "prefix"}), "session.prefix.resolve.v2 requires prefix and owner_id"
    ),
    "session.alias.resolve.v2": _Route(
        "_resolve_session_alias",
        frozenset({"owner_id", "provider_session_id"}),
        "session.alias.resolve.v2 requires provider_session_id and owner_id",
    ),
    "session.subagents.list.v2": _Route("_list_session_subagents"),
    "machine.enrollment.list.v2": _Route(
        "_list_machine_enrollments",
        frozenset({"include_tokenless", "owner_id"}),
        "machine.enrollment.list.v2 requires owner_id and include_tokenless",
    ),
    "machine.health.list.v2": _Route(
        "_list_machine_heartbeats",
        frozenset({"device_id", "include_tokenless", "limit", "owner_id", "recent_after"}),
        "machine.health.list.v2 has invalid parameters",
    ),
    "machine.activity.summary.v2": _Route(
        "_summarize_machine_activity",
        frozenset({"days_back", "owner_id", "utc_offset_minutes"}),
        "machine.activity.summary.v2 has invalid parameters",
    ),
    "session.provider_versions.summary.v2": _Route(
        "_summarize_provider_versions",
        frozenset({"days_back", "owner_id"}),
        "session.provider_versions.summary.v2 has invalid parameters",
    ),
    "machine.workspace.list.v2": _Route(
        "_list_machine_workspaces",
        frozenset({"days_back", "device_id", "limit", "owner_id"}),
        "machine.workspace.list.v2 has invalid parameters",
    ),
    "machine.models.list.v2": _Route(
        "_list_machine_models",
        frozenset({"device_id", "limit", "owner_id"}),
        "machine.models.list.v2 has invalid parameters",
    ),
    "session.provider_recency.list.v2": _Route(
        "_list_provider_recency",
        frozenset({"days_back", "owner_id"}),
        "session.provider_recency.list.v2 has invalid parameters",
    ),
    "backup.snapshot.create.v2": _Route(
        "_create_backup_snapshot", frozenset({"data_root", "output_dir"}), "backup.snapshot.create.v2 has invalid parameters"
    ),
    "storage.source_epoch.open.v2": _Route(
        "_open_source_epoch",
        frozenset(
            {
                "machine_id",
                "opaque_source_id",
                "opened_at",
                "predecessor_source_epoch",
                "provider",
                "range_kind",
                "source_epoch",
                "tenant_id",
            }
        ),
        "storage.source_epoch.open.v2 has invalid parameters",
    ),
    "storage.raw_object.commit.v2": _Route("_commit_raw_object"),
    "storage.source_epoch.manifest.v2": _Route(
        "_read_source_epoch_manifest",
        frozenset({"after_position", "limit", "source_epoch"}),
        "storage.source_epoch.manifest.v2 has invalid parameters",
    ),
    "storage.source_resume.read.v2": _Route(
        "_read_source_resume",
        frozenset({"machine_id", "sources", "tenant_id"}),
        "storage.source_resume.read.v2 has invalid parameters",
    ),
    "storage.source_epoch.precheck.v2": _Route(
        "_precheck_source_epoch",
        frozenset({"machine_id", "opaque_source_id", "predecessor_source_epoch", "provider", "session_id", "source_epoch", "tenant_id"}),
        "storage.source_epoch.precheck.v2 has invalid parameters",
    ),
    "storage.raw_object.exists.batch.v2": _Route(
        "_raw_objects_exist_batch", frozenset({"envelope_ids"}), "storage.raw_object.exists.batch.v2 requires envelope_ids"
    ),
    "storage.session.read.v2": _Route("_read_storage_session"),
    "storage.session.projector.read.v2": _Route(
        "_read_storage_session_for_projector", frozenset({"session_id"}), "storage.session.projector.read.v2 requires session_id"
    ),
    "storage.session.canary.lookup.v2": _Route(
        "_lookup_storage_canary_session",
        frozenset({"max_age_seconds", "observed_at"}),
        "storage.session.canary.lookup.v2 requires observed_at and max_age_seconds",
    ),
    "storage.session.title.candidates.v2": _Route("_list_storage_title_candidates"),
    "storage.session.title.complete.v2": _Route("_complete_storage_title"),
    "storage.session.title.fail.v2": _Route(
        "_fail_storage_title", frozenset({"failed_at", "reason", "session_id"}), "title failure has invalid parameters"
    ),
    "storage.session.title.dependency.reconcile.v2": _Route(
        "_reconcile_storage_title_dependency",
        frozenset({"credential_binding", "credential_generation", "model", "observed_at", "provider"}),
        "title dependency reconcile has invalid parameters",
    ),
    "storage.session.title.dependency.acquire.v2": _Route(
        "_acquire_storage_title_dependency",
        frozenset(
            {
                "credential_binding",
                "credential_generation",
                "lease_seconds",
                "model",
                "observed_at",
                "probe_token",
                "provider",
                "session_id",
            }
        ),
        "title dependency acquire has invalid parameters",
    ),
    "storage.session.title.dependency.fail.v2": _Route(
        "_fail_storage_title_dependency",
        frozenset(
            {
                "credential_binding",
                "credential_generation",
                "failed_at",
                "failure_class",
                "model",
                "probe_token",
                "provider",
                "reason",
                "session_id",
            }
        ),
        "title dependency failure has invalid parameters",
    ),
    "storage.session.title.dependency.recover.v2": _Route(
        "_recover_storage_title_dependency",
        frozenset({"credential_binding", "credential_generation", "incident_id", "model", "probe_token", "provider", "recovered_at"}),
        "title dependency recovery has invalid parameters",
    ),
    "storage.session.title.dependency.health.v2": _Route(
        "_read_storage_title_dependency_health", frozenset(), "title dependency health takes no parameters"
    ),
    "storage.render.unserved.health.v2": _Route("_read_unserved_render_health", frozenset(), "unserved render health takes no parameters"),
    "storage.churn.health.v2": _Route("_read_storage_churn_health", frozenset(), "storage churn health takes no parameters"),
    "storage.session.delete.v2": _Route(
        "_delete_storage_session",
        frozenset({"deleted_at", "deletion_id", "reason", "session_id"}),
        "storage.session.delete.v2 has invalid parameters",
    ),
    "storage.session.relinked_legacy.reconcile.v2": _Route(
        "_reconcile_relinked_legacy_session",
        frozenset({"observed_at", "session_id"}),
        "storage.session.relinked_legacy.reconcile.v2 has invalid parameters",
    ),
    "storage.session.legacy_twin.retire.v2": _Route(
        "_retire_legacy_twin_session",
        frozenset({"observed_at", "session_id", "twin_session_id", "window_seconds"}),
        "storage.session.legacy_twin.retire.v2 has invalid parameters",
    ),
    "storage.render.objects.known.batch.v2": _Route(
        "_render_objects_known_batch",
        frozenset({"object_hashes"}),
        "storage.render.objects.known.batch.v2 requires object_hashes",
    ),
    "storage.raw.reclaim.plan.v2": _Route(
        "_plan_retired_raw_reclaim",
        frozenset({"after_source", "max_objects", "retired_before"}),
        "storage.raw.reclaim.plan.v2 has invalid parameters",
    ),
    "storage.raw.reclaim.mark.v2": _Route(
        "_mark_raw_objects_reclaimed",
        frozenset({"envelope_ids", "proof_envelope_ids", "retired_before"}),
        "storage.raw.reclaim.mark.v2 has invalid parameters",
    ),
    "storage.render.retired.reclaim.v2": _Route(
        "_reclaim_retired_render_objects",
        frozenset({"after_revision", "after_rowid", "limit", "retired_before"}),
        "storage.render.retired.reclaim.v2 has invalid parameters",
    ),
    "storage.session.render_generation.restore.v2": _Route(
        "_restore_storage_render_generation",
        frozenset({"generation_id", "observed_at", "session_id"}),
        "storage.session.render_generation.restore.v2 has invalid parameters",
    ),
    "storage.session.timeline.list.v2": _Route(
        "_list_storage_sessions",
        frozenset({"before_last_activity_at", "before_session_id", "include_test", "limit", "owner_id", "project", "provider"}),
        "storage.session.timeline.list.v2 has invalid parameters",
    ),
    "storage.health.v2": _Route("_read_storage_health"),
    "tenant.funnel.facts.read.v2": _Route("_read_tenant_funnel_facts"),
    "storage.telemetry.summary.v2": _Route(
        "_read_storage_telemetry_summary", frozenset(), "storage.telemetry.summary.v2 takes no parameters"
    ),
    "storage.session.raw_manifest.v2": _Route(
        "_read_storage_session_raw_manifest",
        frozenset({"after_source_key", "limit", "owner_id", "session_id"}),
        "storage.session.raw_manifest.v2 has invalid parameters",
    ),
    "storage.session.raw_neighborhood.v2": _Route(
        "_read_storage_session_raw_neighborhood",
        frozenset({"envelope_id", "owner_id", "session_id"}),
        "storage.session.raw_neighborhood.v2 has invalid parameters",
    ),
    "storage.session.projector.raw_manifest.v2": _Route(
        "_read_storage_session_raw_manifest",
        frozenset({"after_source_key", "limit", "owner_id", "session_id"}),
        "storage.session.projector.raw_manifest.v2 has invalid parameters",
        (("projector", True),),
    ),
    "storage.session.render_manifest.v2": _Route("_read_storage_session_render_manifest"),
    "storage.session.turn_index.v2": _Route(
        "_read_storage_session_turn_index",
        frozenset({"owner_id", "session_id"}),
        "storage.session.turn_index.v2 has invalid parameters",
    ),
    "storage.session.render_objects.list.v2": _Route(
        "_list_storage_session_render_objects",
        frozenset({"after_object_id", "generation_id", "limit", "session_id", "snapshot_revision"}),
        "storage.session.render_objects.list.v2 has invalid parameters",
    ),
    "storage.session.render_objects.ids.v2": _Route(
        "_list_storage_session_render_object_ids",
        frozenset({"after_object_id", "generation_id", "limit", "session_id", "snapshot_revision"}),
        "storage.session.render_objects.ids.v2 has invalid parameters",
    ),
    "storage.session.render_objects.read.v2": _Route(
        "_read_storage_session_render_objects",
        frozenset({"generation_id", "object_ids", "session_id", "snapshot_revision"}),
        "storage.session.render_objects.read.v2 has invalid parameters",
    ),
    "storage.session.purge_manifest.v2": _Route(
        "_read_session_purge_manifest",
        frozenset({"after_key", "after_kind", "limit", "session_id"}),
        "storage.session.purge_manifest.v2 has invalid parameters",
    ),
    "storage.session.owned.list.v2": _Route(
        "_list_owned_sessions",
        frozenset({"after_session_id", "limit", "owner_id"}),
        "storage.session.owned.list.v2 has invalid parameters",
    ),
    "storage.session.semantic_projection.repair.v2": _Route(
        "_repair_storage_semantic_projection",
        frozenset({"generation_id", "objects", "observed_at", "owner_id", "session_id"}),
        "storage.session.semantic_projection.repair.v2 has invalid parameters",
    ),
    "storage.cursor.activity.repair.v2": _Route(
        "_repair_cursor_activity",
        frozenset(
            {
                "dry_run",
                "expected_last_activity_at",
                "expected_started_at",
                "now",
                "session_id",
                "source_last_activity_at",
                "source_started_at",
            }
        ),
        "storage.cursor.activity.repair.v2 has invalid parameters",
    ),
    "storage.media.commit.v2": _Route("_commit_media_object"),
    "storage.media.read.v2": _Route(
        "_read_media_object",
        frozenset({"limit", "media_hash", "owner_id", "session_id"}),
        "storage.media.read.v2 has invalid parameters",
    ),
    "storage.media.exists.batch.v2": _Route(
        "_media_objects_exist_batch",
        frozenset({"media_hashes", "owner_id"}),
        "storage.media.exists.batch.v2 requires media_hashes and owner_id",
    ),
    "projector.state.advance.v2": _Route(
        "_advance_projector_state",
        frozenset({"desired_revision", "observed_at", "projector", "session_id"}),
        "projector.state.advance.v2 has invalid parameters",
    ),
    "projector.state.claim.v2": _Route(
        "_claim_projector_lag",
        frozenset({"claim_token", "lease_seconds", "limit", "now", "projector", "worker_id"}),
        "projector.state.claim.v2 has invalid parameters",
    ),
    "projector.state.complete.v2": _Route(
        "_complete_projector_claim",
        frozenset({"claim_token", "completed_at", "completed_revision", "projector", "session_id"}),
        "projector.state.complete.v2 has invalid parameters",
    ),
    "projector.state.fail.v2": _Route(
        "_fail_projector_claim",
        frozenset({"claim_token", "error_code", "error_message", "failed_at", "projector", "retry_at", "session_id"}),
        "projector.state.fail.v2 has invalid parameters",
    ),
    "projector.state.list_lag.v2": _Route(
        "_list_projector_lag",
        frozenset({"after_session_id", "limit", "projector"}),
        "projector.state.list_lag.v2 has invalid parameters",
    ),
    "projector.coverage.read.v2": _Route(
        "_read_projector_coverage", frozenset({"projector"}), "projector.coverage.read.v2 has invalid parameters"
    ),
    "projector.state.requeue.v2": _Route(
        "_requeue_projector_states",
        frozenset({"observed_at", "projector", "session_ids"}),
        "projector.state.requeue.v2 has invalid parameters",
    ),
    "projector.store.bind.v2": _Route(
        "_bind_projector_store",
        frozenset({"observed_at", "projector", "schema_generation", "store_id"}),
        "projector.store.bind.v2 has invalid parameters",
    ),
    "migration.run.summary.v2": _Route("_summarize_migration_run", frozenset({"run_id"}), "migration.run.summary.v2 requires run_id"),
}
