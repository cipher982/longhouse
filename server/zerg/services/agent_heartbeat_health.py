"""Machine-facing transport health summaries derived from latest heartbeats."""

from __future__ import annotations

import json
from dataclasses import dataclass
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from typing import Any

from sqlalchemy import func
from sqlalchemy.orm import Session

from zerg.models.agents import AgentHeartbeat
from zerg.schemas.history_import import HistoryImportSnapshot
from zerg.schemas.observability import MachineResourceUsage
from zerg.services.archive_backlog import default_archive_backlog
from zerg.services.archive_backlog import normalize_archive_backlog
from zerg.services.transport_health import TransportHealthAssessment
from zerg.services.transport_health import assess_transport_health
from zerg.services.transport_health import transport_health_sample_from_heartbeat
from zerg.utils.time import normalize_utc
from zerg.utils.time import utc_now

# The engine publishes its monotonic shipping-progress observation every 60s;
# allow one missed heartbeat before hosted health calls the producer stale.
DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS = 2 * 60
DEFAULT_MACHINE_HEALTH_RECENT_WITHIN_SECONDS = 72 * 60 * 60

_STATE_SORT_ORDER = {
    "broken": 0,
    "offline": 1,
    "degraded": 2,
    "unknown": 3,
    "healthy": 4,
}

_MACHINE_ACTION_IDS_BY_REASON: dict[str, str] = {
    "heartbeat_stale": "inspect_transport",
    "engine_offline": "inspect_transport",
    "reported_offline": "inspect_transport",
    "connect_errors": "inspect_transport",
    "server_errors": "inspect_transport",
    "rate_limited": "inspect_transport",
    "retryable_client_errors": "inspect_transport",
    "ship_stalled": "inspect_transport",
    "payload_rejected": "inspect_shipping",
    "payload_too_large": "inspect_shipping",
    "parse_errors": "inspect_shipping",
    "spool_dead": "inspect_shipping",
    "spool_dead_letters": "inspect_shipping",
    "outbox_stuck": "inspect_shipping",
    "archive_dead_lettered": "inspect_archive",
    "archive_repair_paused": "inspect_archive",
    "disk_critically_low": "free_disk_space",
    "disk_low": "free_disk_space",
    "engine_status_missing": "repair_machine",
    "engine_status_unreadable": "repair_machine",
    "engine_status_stale": "repair_machine",
    "engine_projection_stale": "repair_machine",
    "engine_status_age_unknown": "inspect_local_health",
    "engine_status_aging": "inspect_local_health",
    "engine_status_sessions_invalid": "inspect_local_health",
    "engine_status_sessions_missing": "inspect_local_health",
    "engine_reconciliation_failed": "inspect_local_health",
    "engine_reconciliation_stale": "inspect_local_health",
    "engine_reconciling": "inspect_local_health",
    "storage_v2_sources_blocked": "inspect_storage_source",
    "storage_v2_sources_unresolved": "inspect_storage_source",
    "storage_v2_sources_proof_unknown": "inspect_storage_source",
    "storage_v2_outbox_unreadable": "inspect_storage_outbox",
    "transcript_records_skipped": "inspect_shipping",
    "managed_session_control_degraded": "inspect_managed_session",
    "managed_session_detached": "inspect_managed_session",
    "managed_unknown_phase": "inspect_managed_session",
    "orphaned_managed_bridge": "stop_managed_bridge",
    "provider_cli_version_unknown": "inspect_provider",
    "provider_live_route_e2e_warning": "inspect_provider",
    "provider_release_blocked": "inspect_provider",
    "provider_support_needs_attention": "inspect_provider",
    "service_generation_mismatch": "repair_machine",
    "service_machine_name_mismatch": "repair_machine",
    "service_not_installed": "repair_machine",
    "service_state_hash_mismatch": "repair_machine",
    "managed_launch_recovery_exhausted": "inspect_managed_session",
    "managed_launch_recovery_active": "inspect_managed_session",
    "managed_launch_recovery_unreadable": "inspect_managed_session",
}


def suggested_action_ids_for_machine_reasons(reasons: tuple[str, ...] | list[str]) -> tuple[str, ...]:
    action_ids: list[str] = []
    for reason in reasons:
        action_id = _MACHINE_ACTION_IDS_BY_REASON.get(reason)
        if action_id is not None and action_id not in action_ids:
            action_ids.append(action_id)
    if reasons and not action_ids:
        action_ids.append("inspect_transport")
    return tuple(action_ids)


@dataclass(frozen=True)
class MachineTransportHealthSummary:
    device_id: str
    version: str | None
    last_heartbeat_at: datetime
    heartbeat_age_seconds: int
    stale_after_seconds: int
    is_stale: bool
    status: str
    status_reason: str
    status_summary: str
    reasons: tuple[str, ...]
    suggested_action_ids: tuple[str, ...]
    last_ship_at: datetime | None
    last_ship_attempt_at: datetime | None
    last_ship_result: str | None
    last_ship_latency_ms: int | None
    last_ship_http_status: int | None
    last_ship_error_kind: str | None
    last_ship_error_message: str | None
    ship_attempts_1h: int
    ship_successes_1h: int
    ship_success_rate_1h: float | None
    ship_rate_limited_1h: int
    ship_server_errors_1h: int
    ship_payload_rejections_1h: int
    ship_payload_too_large_1h: int
    ship_retryable_client_errors_1h: int
    ship_connect_errors_1h: int
    ship_latency_p50_ms_1h: int | None
    ship_latency_p95_ms_1h: int | None
    ship_attempts_10m: int | None
    ship_successes_10m: int | None
    ship_rate_limited_10m: int | None
    ship_server_errors_10m: int | None
    ship_retryable_client_errors_10m: int | None
    ship_connect_errors_10m: int | None
    spool_pending: int
    spool_dead: int
    archive_repair: dict[str, Any]
    runtime_event_outbox: dict[str, Any] | None
    history_import: HistoryImportSnapshot
    resource_usage: MachineResourceUsage | None
    parse_errors_1h: int
    disk_free_bytes: int
    is_offline: bool
    # The Machine Agent's own native-update report (engine `update.rs`
    # `UpdateStatus`), verbatim. None when the engine predates update checks.
    update: dict[str, Any] | None = None


def list_machine_transport_health(
    db: Session,
    *,
    device_id: str | None = None,
    status: str | None = None,
    stale_after_seconds: int = DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS,
    recent_within_seconds: int | None = None,
    limit: int = 20,
    heartbeat_model: type[Any] = AgentHeartbeat,
) -> tuple[list[MachineTransportHealthSummary], int]:
    if device_id:
        summary_map = load_machine_transport_health_map(
            db,
            device_ids=[device_id],
            stale_after_seconds=stale_after_seconds,
            recent_within_seconds=recent_within_seconds,
            heartbeat_model=heartbeat_model,
        )
        rows = list(summary_map.values())
    else:
        rows = list(
            load_machine_transport_health_map(
                db,
                stale_after_seconds=stale_after_seconds,
                recent_within_seconds=recent_within_seconds,
                heartbeat_model=heartbeat_model,
            ).values()
        )
    return _filter_machine_transport_health(rows, status=status, limit=limit)


def machine_transport_health_from_catalog_rows(
    rows: list[dict[str, Any]],
    *,
    status: str | None = None,
    stale_after_seconds: int = DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS,
    limit: int = 20,
) -> tuple[list[MachineTransportHealthSummary], int]:
    now = utc_now()
    summaries = [
        build_machine_transport_health_summary(
            SimpleNamespace(**_decode_catalog_heartbeat(row)),
            stale_after_seconds=stale_after_seconds,
            now=now,
        )
        for row in rows
    ]
    return _filter_machine_transport_health(summaries, status=status, limit=limit)


def _filter_machine_transport_health(
    summaries: list[MachineTransportHealthSummary],
    *,
    status: str | None,
    limit: int,
) -> tuple[list[MachineTransportHealthSummary], int]:
    if status is not None:
        summaries = [item for item in summaries if item.status == status]
    summaries.sort(
        key=lambda item: (
            _STATE_SORT_ORDER.get(item.status, 99),
            -item.last_heartbeat_at.timestamp(),
            item.device_id,
        )
    )
    total = len(summaries)
    return summaries[:limit], total


def _decode_catalog_heartbeat(row: dict[str, Any]) -> dict[str, Any]:
    decoded = {
        "version": None,
        "last_ship_at": None,
        "last_ship_attempt_at": None,
        "last_ship_result": None,
        "last_ship_latency_ms": None,
        "last_ship_http_status": None,
        "spool_pending": 0,
        "spool_dead": 0,
        "parse_errors_1h": 0,
        "ship_attempts_1h": 0,
        "ship_successes_1h": 0,
        "ship_rate_limited_1h": 0,
        "ship_server_errors_1h": 0,
        "ship_payload_rejections_1h": 0,
        "ship_payload_too_large_1h": 0,
        "ship_retryable_client_errors_1h": 0,
        "ship_connect_errors_1h": 0,
        "ship_latency_p50_ms_1h": None,
        "ship_latency_p95_ms_1h": None,
        "disk_free_bytes": 0,
        "is_offline": 0,
        "raw_json": "{}",
        **row,
    }
    for field in ("received_at", "last_ship_at", "last_ship_attempt_at"):
        value = decoded.get(field)
        if isinstance(value, str):
            decoded[field] = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return decoded


def load_machine_transport_health_map(
    db: Session,
    *,
    device_ids: list[str] | tuple[str, ...] | set[str] | None = None,
    stale_after_seconds: int = DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS,
    recent_within_seconds: int | None = None,
    heartbeat_model: type[Any] = AgentHeartbeat,
) -> dict[str, MachineTransportHealthSummary]:
    # Heartbeats are append-only server-side writes, so max(id) gives us the
    # newest durable row per device without a timestamp self-join.
    recent_after = None
    normalized_recent_within_seconds = int(recent_within_seconds) if recent_within_seconds is not None else None
    if normalized_recent_within_seconds is not None and normalized_recent_within_seconds > 0:
        recent_after = utc_now() - timedelta(seconds=normalized_recent_within_seconds)
    latest_ids = db.query(func.max(heartbeat_model.id).label("heartbeat_id"))
    normalized_device_ids = sorted({str(device_id).strip() for device_id in device_ids or [] if str(device_id).strip()})
    if normalized_device_ids:
        latest_ids = latest_ids.filter(heartbeat_model.device_id.in_(normalized_device_ids))
    if recent_after is not None:
        latest_ids = latest_ids.filter(heartbeat_model.received_at >= recent_after)
    latest_ids = latest_ids.group_by(heartbeat_model.device_id).subquery()

    rows = db.query(heartbeat_model).join(latest_ids, heartbeat_model.id == latest_ids.c.heartbeat_id).all()
    now = utc_now()
    return {
        row.device_id: build_machine_transport_health_summary(
            row,
            stale_after_seconds=stale_after_seconds,
            now=now,
        )
        for row in rows
    }


def build_machine_transport_health_summary(
    row: Any,
    *,
    stale_after_seconds: int,
    now: datetime | None = None,
) -> MachineTransportHealthSummary:
    observed_now = normalize_utc(now) if now is not None else utc_now()
    last_heartbeat_at = normalize_utc(row.received_at) or observed_now
    heartbeat_age_seconds = max(0, int((observed_now - last_heartbeat_at).total_seconds()))

    sample = transport_health_sample_from_heartbeat(row)
    transport = assess_transport_health(sample)

    ship_attempts_1h = sample.ship_attempts_1h
    ship_successes_1h = sample.ship_successes_1h
    ship_success_rate_1h = sample.ship_success_rate_1h
    spool_pending = sample.spool_pending
    spool_dead = sample.spool_dead
    archive_repair = _archive_repair_from_heartbeat(row, spool_pending=spool_pending)
    runtime_event_outbox_value = _heartbeat_payload(row).get("runtime_event_outbox")
    runtime_event_outbox = runtime_event_outbox_value if isinstance(runtime_event_outbox_value, dict) else None
    update_value = _heartbeat_payload(row).get("update")
    local_facts = _local_health_facts_from_heartbeat(row)
    history_import = _history_import_from_heartbeat(row)
    resource_usage = _resource_usage_from_payload(_heartbeat_payload(row).get("resource_usage"))
    parse_errors_1h = sample.parse_errors_1h
    ship_rate_limited_1h = sample.ship_rate_limited_1h
    ship_server_errors_1h = sample.ship_server_errors_1h
    ship_payload_rejections_1h = sample.ship_payload_rejections_1h
    ship_payload_too_large_1h = sample.ship_payload_too_large_1h
    ship_retryable_client_errors_1h = sample.ship_retryable_client_errors_1h
    ship_connect_errors_1h = sample.ship_connect_errors_1h
    ship_attempts_10m = sample.ship_attempts_10m
    ship_successes_10m = sample.ship_successes_10m
    ship_rate_limited_10m = sample.ship_rate_limited_10m
    ship_server_errors_10m = sample.ship_server_errors_10m
    ship_retryable_client_errors_10m = sample.ship_retryable_client_errors_10m
    ship_connect_errors_10m = sample.ship_connect_errors_10m
    disk_free_bytes = int(row.disk_free_bytes or 0)
    is_offline = sample.is_offline
    is_stale = heartbeat_age_seconds > stale_after_seconds
    reasons = _overlay_archive_repair_reasons(
        _overlay_heartbeat_staleness(
            transport=transport,
            is_stale=is_stale,
        ),
        archive_repair=archive_repair,
    )
    reasons = _overlay_local_health_reasons(reasons, local_facts)
    heartbeat_status, heartbeat_status_reason, heartbeat_status_summary = _overlay_heartbeat_status(
        transport=transport,
        is_stale=is_stale,
        heartbeat_age_seconds=heartbeat_age_seconds,
    )
    status, status_reason, status_summary = _overlay_archive_repair_status(
        heartbeat_status,
        heartbeat_status_reason,
        heartbeat_status_summary,
        archive_repair=archive_repair,
    )
    status, status_reason, status_summary = _overlay_local_health_status(
        status,
        status_reason,
        status_summary,
        local_facts=local_facts,
    )
    suggested_action_ids = suggested_action_ids_for_machine_reasons(reasons)

    return MachineTransportHealthSummary(
        device_id=row.device_id,
        version=row.version,
        last_heartbeat_at=last_heartbeat_at,
        heartbeat_age_seconds=heartbeat_age_seconds,
        stale_after_seconds=stale_after_seconds,
        is_stale=is_stale,
        status=status,
        status_reason=status_reason,
        status_summary=status_summary,
        reasons=tuple(reasons),
        suggested_action_ids=suggested_action_ids,
        last_ship_at=normalize_utc(row.last_ship_at),
        last_ship_attempt_at=normalize_utc(row.last_ship_attempt_at),
        last_ship_result=row.last_ship_result,
        last_ship_latency_ms=row.last_ship_latency_ms,
        last_ship_http_status=row.last_ship_http_status,
        last_ship_error_kind=sample.last_ship_error_kind,
        last_ship_error_message=sample.last_ship_error_message,
        ship_attempts_1h=ship_attempts_1h,
        ship_successes_1h=ship_successes_1h,
        ship_success_rate_1h=ship_success_rate_1h,
        ship_rate_limited_1h=ship_rate_limited_1h,
        ship_server_errors_1h=ship_server_errors_1h,
        ship_payload_rejections_1h=ship_payload_rejections_1h,
        ship_payload_too_large_1h=ship_payload_too_large_1h,
        ship_retryable_client_errors_1h=ship_retryable_client_errors_1h,
        ship_connect_errors_1h=ship_connect_errors_1h,
        ship_latency_p50_ms_1h=row.ship_latency_p50_ms_1h,
        ship_latency_p95_ms_1h=row.ship_latency_p95_ms_1h,
        ship_attempts_10m=ship_attempts_10m,
        ship_successes_10m=ship_successes_10m,
        ship_rate_limited_10m=ship_rate_limited_10m,
        ship_server_errors_10m=ship_server_errors_10m,
        ship_retryable_client_errors_10m=ship_retryable_client_errors_10m,
        ship_connect_errors_10m=ship_connect_errors_10m,
        spool_pending=spool_pending,
        spool_dead=spool_dead,
        archive_repair=archive_repair,
        history_import=history_import,
        resource_usage=resource_usage,
        parse_errors_1h=parse_errors_1h,
        runtime_event_outbox=runtime_event_outbox,
        disk_free_bytes=disk_free_bytes,
        is_offline=is_offline,
        update=update_value if isinstance(update_value, dict) else None,
    )


def _archive_repair_from_heartbeat(row: AgentHeartbeat, *, spool_pending: int) -> dict[str, Any]:
    raw = _heartbeat_payload(row)
    archive_backlog = raw.get("archive_backlog")
    if isinstance(archive_backlog, dict):
        return normalize_archive_backlog(archive_backlog, source="heartbeat")
    fallback = default_archive_backlog(source="heartbeat_legacy")
    if spool_pending > 0:
        fallback.update({"state": "pending", "mode": "trickle", "pending_ranges": int(spool_pending)})
    return fallback


def _heartbeat_payload(row: Any) -> dict[str, Any]:
    raw_json = getattr(row, "raw_json", None)
    if not raw_json:
        return {}
    try:
        parsed = json.loads(raw_json)
    except (TypeError, ValueError):
        return {}
    return parsed if isinstance(parsed, dict) else {}


def _resource_usage_from_payload(value: Any) -> MachineResourceUsage | None:
    if value is None:
        return None
    try:
        return MachineResourceUsage.model_validate(value)
    except ValueError:
        return None


def _nonnegative_int(value: Any) -> int:
    if value is None or isinstance(value, bool) or not isinstance(value, int):
        return 0
    return max(0, value)


def _optional_nonnegative_int(value: Any) -> int | None:
    if value is None:
        return None
    if isinstance(value, bool) or not isinstance(value, int) or value < 0:
        return None
    return value


def _counter_is_malformed(value: Any, *, present: bool) -> bool:
    return present and _optional_nonnegative_int(value) is None


def _storage_outbox_error(value: Any, *, present: bool) -> str | None:
    """Treat non-string producer errors as unreadable evidence, not as clear."""
    if not present or value is None:
        return None
    if isinstance(value, str):
        return value.strip() or None
    return "storage_v2_outbox error is not a string"


# How long after a transcript record was skipped machine health still says so.
_SKIPPED_RECORD_ATTENTION = timedelta(days=7)


def _skipped_record_is_recent(storage: dict[str, Any], *, observed_at: datetime) -> bool:
    """Whether the engine skipped an oversized transcript record recently.

    The record shipped as a notice, so nothing is stuck; the machine is only
    marked degraded for a while so the skip is seen, not for good.
    """
    if _nonnegative_int(storage.get("skipped_record_count")) == 0:
        return False
    latest = storage.get("latest_skipped_record_at")
    if not isinstance(latest, str):
        return False
    try:
        skipped_at = normalize_utc(datetime.fromisoformat(latest.replace("Z", "+00:00")))
    except ValueError:
        return False
    return skipped_at is not None and observed_at - skipped_at <= _SKIPPED_RECORD_ATTENTION


def _local_health_facts_from_heartbeat(row: Any) -> dict[str, Any]:
    """Reduce local health facts shipped in a heartbeat for hosted readers.

    The machine API is a second consumer of the same engine evidence as the
    local CLI/Desktop. It must not report healthy while durable source work or
    managed-launch recovery is already known to be broken on the owner host.
    """
    raw = _heartbeat_payload(row)
    storage_present = "storage_v2_outbox" in raw
    storage_value = raw.get("storage_v2_outbox")
    storage = storage_value if isinstance(storage_value, dict) else None
    recovery_present = "managed_launch_recovery" in raw
    recovery_value = raw.get("managed_launch_recovery")
    recovery = recovery_value if isinstance(recovery_value, dict) else None
    reasons: list[str] = []
    broken_reasons: list[str] = []
    degraded_reasons: list[str] = []

    if storage is None and storage_present:
        reasons.append("storage_v2_outbox_unreadable")
        broken_reasons.append("storage_v2_outbox_unreadable")
    elif storage is not None:
        blocked_value = storage.get("blocked_source_count")
        unresolved_value = storage.get("unresolved_blocked_source_count")
        reconciling_value = storage.get("reconciling_blocked_source_count")
        blocked = _nonnegative_int(blocked_value)
        unresolved = _optional_nonnegative_int(unresolved_value)
        proof_unknown = (
            _counter_is_malformed(
                blocked_value,
                present="blocked_source_count" in storage,
            )
            or _counter_is_malformed(
                unresolved_value,
                present="unresolved_blocked_source_count" in storage,
            )
            or _counter_is_malformed(
                reconciling_value,
                present="reconciling_blocked_source_count" in storage,
            )
            or (unresolved is None and blocked > 0)
        )
        if blocked > 0 and (unresolved is None or unresolved == 0):
            reasons.append("storage_v2_sources_blocked")
            degraded_reasons.append("storage_v2_sources_blocked")
        if unresolved is not None and unresolved > 0:
            reasons.append("storage_v2_sources_unresolved")
            broken_reasons.append("storage_v2_sources_unresolved")
        if proof_unknown:
            reasons.append("storage_v2_sources_proof_unknown")
            degraded_reasons.append("storage_v2_sources_proof_unknown")
        if _storage_outbox_error(storage.get("error"), present="error" in storage):
            reasons.append("storage_v2_outbox_unreadable")
            broken_reasons.append("storage_v2_outbox_unreadable")
        # Judged against when the heartbeat was sent, so an old heartbeat
        # read later still says what it said then.
        observed_at = normalize_utc(getattr(row, "received_at", None)) or utc_now()
        if _skipped_record_is_recent(storage, observed_at=observed_at):
            reasons.append("transcript_records_skipped")
            degraded_reasons.append("transcript_records_skipped")

    if recovery_present and recovery is None:
        reasons.append("managed_launch_recovery_unreadable")
        broken_reasons.append("managed_launch_recovery_unreadable")
    elif recovery is not None:
        required_fields = ("exhausted_count", "active_count", "scan_error")
        malformed = any(field not in recovery for field in required_fields) or any(
            _counter_is_malformed(recovery.get(field), present=True) for field in ("exhausted_count", "active_count")
        )
        scan_error = recovery.get("scan_error")
        if not isinstance(scan_error, bool):
            malformed = True
        if malformed:
            reasons.append("managed_launch_recovery_unreadable")
            broken_reasons.append("managed_launch_recovery_unreadable")
        if _nonnegative_int(recovery.get("exhausted_count")) > 0:
            reasons.append("managed_launch_recovery_exhausted")
            degraded_reasons.append("managed_launch_recovery_exhausted")
        if _nonnegative_int(recovery.get("active_count")) > 0:
            reasons.append("managed_launch_recovery_active")
            degraded_reasons.append("managed_launch_recovery_active")
        if scan_error is True and "managed_launch_recovery_unreadable" not in reasons:
            reasons.append("managed_launch_recovery_unreadable")
            broken_reasons.append("managed_launch_recovery_unreadable")

    return {
        "reasons": tuple(reasons),
        "broken_reasons": tuple(broken_reasons),
        "degraded_reasons": tuple(degraded_reasons),
    }


def _overlay_local_health_reasons(
    reasons: tuple[str, ...],
    local_facts: dict[str, Any],
) -> tuple[str, ...]:
    result = list(reasons)
    for reason in local_facts.get("reasons", ()):
        if reason not in result:
            result.append(reason)
    return tuple(result)


def _overlay_local_health_status(
    status: str,
    status_reason: str,
    status_summary: str,
    *,
    local_facts: dict[str, Any],
) -> tuple[str, str, str]:
    # A stale heartbeat is already explicitly offline; do not turn old local
    # facts into a stronger current claim. For a live/degraded heartbeat,
    # durable local failures must dominate a false healthy result.
    broken_reasons = tuple(local_facts.get("broken_reasons", ()))
    degraded_reasons = tuple(local_facts.get("degraded_reasons", ()))
    if status != "offline" and broken_reasons and status != "broken":
        reason = broken_reasons[0]
        return "broken", reason, f"Local machine recovery requires attention: {reason}."
    if status == "healthy" and degraded_reasons:
        reason = degraded_reasons[0]
        if reason == "transcript_records_skipped":
            return (
                "degraded",
                reason,
                "A transcript record too large to sync was skipped. The rest of the session synced.",
            )
        return "degraded", reason, f"Local machine health is degraded: {reason}."
    return status, status_reason, status_summary


def _history_import_from_heartbeat(row: AgentHeartbeat) -> HistoryImportSnapshot:
    raw_json = getattr(row, "raw_json", None)
    if not raw_json:
        return HistoryImportSnapshot.unavailable()
    try:
        raw = json.loads(raw_json)
    except (TypeError, ValueError):
        return HistoryImportSnapshot.unavailable()
    if not isinstance(raw, dict) or not isinstance(raw.get("history_import"), dict):
        return HistoryImportSnapshot.unavailable()
    try:
        return HistoryImportSnapshot.model_validate(raw["history_import"])
    except ValueError:
        return HistoryImportSnapshot.unavailable()


def _archive_dead_count(archive_repair: dict[str, Any], key: str) -> int:
    value = archive_repair.get(key)
    if value is None or isinstance(value, bool):
        return 0
    try:
        return max(0, int(value))
    except (TypeError, ValueError):
        return 0


def _archive_has_dead_letters(archive_repair: dict[str, Any]) -> bool:
    return (
        str(archive_repair.get("state") or "").strip() == "dead_lettered"
        or _archive_dead_count(archive_repair, "dead_ranges") > 0
        or _archive_dead_count(archive_repair, "dead_bytes") > 0
    )


def _archive_dead_letter_summary(archive_repair: dict[str, Any]) -> str:
    dead_ranges = _archive_dead_count(archive_repair, "dead_ranges")
    if dead_ranges > 0:
        return f"{dead_ranges} dead-letter archive range(s) need attention."
    dead_bytes = _archive_dead_count(archive_repair, "dead_bytes")
    if dead_bytes > 0:
        return f"{dead_bytes} dead-letter archive byte(s) need attention."
    return "Archive repair has dead-lettered work."


def _archive_repair_is_paused(archive_repair: dict[str, Any]) -> bool:
    return str(archive_repair.get("mode") or "").strip() == "paused" or str(archive_repair.get("state") or "").strip() == "paused"


def _overlay_archive_repair_reasons(
    reasons: tuple[str, ...],
    *,
    archive_repair: dict[str, Any],
) -> tuple[str, ...]:
    if _archive_has_dead_letters(archive_repair) and "archive_dead_lettered" not in reasons:
        reasons = (*reasons, "archive_dead_lettered")
    if _archive_repair_is_paused(archive_repair) and "archive_repair_paused" not in reasons:
        reasons = (*reasons, "archive_repair_paused")
    return reasons


def _overlay_archive_repair_status(
    status: str,
    status_reason: str,
    status_summary: str,
    *,
    archive_repair: dict[str, Any],
) -> tuple[str, str, str]:
    if status == "healthy" and _archive_has_dead_letters(archive_repair):
        return (
            "degraded",
            "archive_dead_lettered",
            _archive_dead_letter_summary(archive_repair),
        )
    if status == "healthy" and _archive_repair_is_paused(archive_repair):
        return (
            "degraded",
            "archive_repair_paused",
            "Archive repair is paused; inspect the local archive state.",
        )
    return status, status_reason, status_summary


def _overlay_heartbeat_staleness(
    *,
    transport: TransportHealthAssessment,
    is_stale: bool,
) -> tuple[str, ...]:
    reasons = list(transport.reasons)
    if is_stale and "heartbeat_stale" not in reasons:
        reasons.insert(0, "heartbeat_stale")
    return tuple(reasons)


def _overlay_heartbeat_status(
    *,
    transport: TransportHealthAssessment,
    is_stale: bool,
    heartbeat_age_seconds: int,
) -> tuple[str, str, str]:
    # Heartbeat freshness is a hosted-only liveness overlay. Keep continuity
    # failures broken, but let stale heartbeats supersede non-broken in-band
    # transport states such as "reported_offline".
    if is_stale and transport.status != "broken":
        return (
            "offline",
            "heartbeat_stale",
            f"Last heartbeat {heartbeat_age_seconds}s ago.",
        )
    return (
        transport.status,
        transport.status_reason,
        transport.status_summary,
    )
