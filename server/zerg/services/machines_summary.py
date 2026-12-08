"""One read model for the Machines surface: directory, activity and sync per machine.

The Machines page (web) and the Machines screen (iOS) show, for every enrolled
machine, three independent axes side by side: the live control connection
(the machine directory), what happened there (sessions started per day, the
latest session, and what the Timeline currently shows under "Live now"), and
whether its Machine Agent is shipping (the latest catalog heartbeat). Each axis
comes from its own authority and none is inferred from another.
"""

from __future__ import annotations

from datetime import date
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from uuid import UUID

from zerg.build_info import BuildIdentityMissing
from zerg.build_info import load as load_build_identity
from zerg.schemas.history_import import effective_history_import_state
from zerg.schemas.machines import MachineActivity
from zerg.schemas.machines import MachineActivityDay
from zerg.schemas.machines import MachineHistorySync
from zerg.schemas.machines import MachineProjectCount
from zerg.schemas.machines import MachineSessionBrief
from zerg.schemas.machines import MachinesSummaryResponse
from zerg.schemas.machines import MachineSummary
from zerg.schemas.machines import MachineSync
from zerg.schemas.machines import MachineUpdate
from zerg.services.agent_heartbeat_health import MachineTransportHealthSummary
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows
from zerg.services.catalog_read_gateway import enrolled_machines
from zerg.services.catalog_read_gateway import machine_activity
from zerg.services.catalog_read_gateway import machine_heartbeats
from zerg.services.live_catalog_timeline import read_live_catalog_sessions
from zerg.services.machine_status import directory_entry_response
from zerg.services.machine_status import machine_status
from zerg.services.machines_directory import build_machines_directory
from zerg.services.machines_directory import is_runtime_host_machine
from zerg.services.machines_directory import machine_known_only_from_sessions

LIVE_SESSIONS_SHOWN = 5
# Sync evidence older than this is not shown at all: a machine that has not
# reported in a month has no sync state worth describing.
SYNC_EVIDENCE_WINDOW = timedelta(days=30)
# The catalog's batch session read takes at most this many ids per call.
_SESSION_BATCH_LIMIT = 20


def build_machines_summary(*, owner_id: int, days: int, utc_offset_minutes: int) -> MachinesSummaryResponse:
    enrollments = enrolled_machines(owner_id).get("enrollments", [])
    directory = build_machines_directory(owner_id=owner_id, enrollments=enrollments)
    activity_payload = machine_activity(owner_id=owner_id, days_back=days, utc_offset_minutes=utc_offset_minutes)
    observed_at = _parse_datetime(activity_payload.get("observed_at")) or datetime.now(timezone.utc)
    heartbeats = machine_heartbeats(
        owner_id=owner_id,
        device_id=None,
        recent_after=(observed_at - SYNC_EVIDENCE_WINDOW).isoformat(),
        limit=100,
    )
    transport, _total = machine_transport_health_from_catalog_rows(heartbeats.get("heartbeats", []), limit=100)
    sync_by_device = {item.device_id: item for item in transport}
    activity_by_device = {str(item["device_id"]): item for item in activity_payload.get("machines", [])}

    last_day = (observed_at + timedelta(minutes=utc_offset_minutes)).date()
    first_day = last_day - timedelta(days=days - 1)
    calendar = [first_day + timedelta(days=offset) for offset in range(days)]

    listed = [directory_entry_response(entry.to_response()) for entry in directory]
    listed_ids = {machine.device_id for machine in listed}
    # The machine this Runtime Host runs on can have imported sessions without
    # ever running a Machine Agent (a one-shot import where there is no systemd).
    # It is listed anyway, so the page can say sync is not running there.
    unreported = [
        directory_entry_response(machine_known_only_from_sessions(device_id).to_response())
        for device_id in sorted(activity_by_device)
        if device_id not in listed_ids and is_runtime_host_machine(device_id)
    ]

    machines: list[MachineSummary] = []
    for machine in [*listed, *unreported]:
        activity = _activity(activity_by_device.get(machine.device_id), calendar=calendar, owner_id=owner_id)
        sync = _sync(sync_by_device.get(machine.device_id))
        runs_runtime_host = is_runtime_host_machine(machine.device_id, machine.machine_name)
        machines.append(
            MachineSummary(
                machine=machine,
                activity=activity,
                sync=sync,
                status=machine_status(machine, activity=activity, sync=sync, runs_runtime_host=runs_runtime_host),
            )
        )
    return MachinesSummaryResponse(
        generated_at=observed_at,
        days=days,
        utc_offset_minutes=utc_offset_minutes,
        first_day=first_day.isoformat(),
        last_day=last_day.isoformat(),
        runtime_host_version=_runtime_host_version(),
        machines=machines,
    )


def _runtime_host_version() -> str | None:
    try:
        return load_build_identity().qualified_version
    except BuildIdentityMissing:
        return None


def _activity(
    raw: dict[str, Any] | None,
    *,
    calendar: list[date],
    owner_id: int,
) -> MachineActivity:
    raw = raw or {}
    by_day = {str(item["date"]): dict(item.get("by_provider") or {}) for item in raw.get("daily", [])}
    daily = [
        MachineActivityDay(
            date=day.isoformat(), total=sum(by_day.get(day.isoformat(), {}).values()), by_provider=by_day.get(day.isoformat(), {})
        )
        for day in calendar
    ]
    latest = raw.get("latest")
    live_count, live_sessions = _live_sessions(owner_id=owner_id, session_ids=list(raw.get("open_session_ids") or []))
    return MachineActivity(
        sessions_started=int(raw.get("sessions_started") or 0),
        daily=daily,
        top_projects=[MachineProjectCount(**item) for item in raw.get("top_projects", [])],
        latest_session=(
            MachineSessionBrief(
                session_id=str(latest["session_id"]),
                title=str(latest.get("title") or ""),
                project=latest.get("project"),
                provider=latest.get("provider"),
                last_activity_at=_parse_datetime(latest.get("last_activity_at")),
            )
            if isinstance(latest, dict)
            else None
        ),
        live_count=live_count,
        live_sessions=live_sessions,
    )


def _live_sessions(*, owner_id: int, session_ids: list[str]) -> tuple[int, list[MachineSessionBrief]]:
    """Project the served working set of the machine's open candidates.

    The catalog's open flag is a superset of what the Timeline calls open, so
    each candidate id from the activity snapshot is projected and only a
    served ``working_set == "open"`` counts. Reading ids, not timeline pages,
    keeps unread history from crowding them out and cannot skip or repeat a
    session between pages.
    """

    live = []
    for start in range(0, len(session_ids), _SESSION_BATCH_LIMIT):
        chunk = [UUID(session_id) for session_id in session_ids[start : start + _SESSION_BATCH_LIMIT]]
        for projected, _alias, _commit_seq in read_live_catalog_sessions(chunk, owner_id=owner_id, include_hidden=True):
            if projected is not None and projected.session_state.working_set == "open":
                live.append(projected)
    live.sort(key=lambda head: head.last_activity_at or datetime.min.replace(tzinfo=timezone.utc), reverse=True)
    return len(live), [
        MachineSessionBrief(
            session_id=head.id,
            title=head.timeline_title or head.anchor_title or head.summary_title or "",
            project=head.project,
            provider=head.provider,
            last_activity_at=head.last_activity_at,
            activity_state=head.session_state.activity.state,
        )
        for head in live[:LIVE_SESSIONS_SHOWN]
    ]


def _text(value: Any) -> str | None:
    return value.strip() or None if isinstance(value, str) else None


def _update(report: dict[str, Any] | None, *, engine_version: str | None) -> MachineUpdate | None:
    """The Machine Agent's update report, with a state word the web can show."""
    if not report:
        return None
    available = report.get("update_available")
    if report.get("restart_required") is True:
        state = "restart_pending"
    elif available is True:
        state = "available"
    elif available is False:
        state = "current"
    else:
        state = "unknown"
    return MachineUpdate(
        state=state,
        installed_version=_text(report.get("installed_version")) or engine_version,
        latest_version=_text(report.get("latest_version")),
        staged_version=_text(report.get("staged_version")),
        policy=_text(report.get("policy")),
        pinned_version=_text(report.get("pinned_version")),
        blocked_reason=_text(report.get("apply_blocked_reason")),
        last_error=_text(report.get("last_error")),
        checked_at=_parse_datetime(report.get("checked_at")),
    )


def _sync(item: MachineTransportHealthSummary | None) -> MachineSync | None:
    if item is None:
        return None
    history = item.history_import
    inventory = history.inventory
    progress = history.progress
    return MachineSync(
        reported_at=item.last_heartbeat_at,
        report_age_seconds=item.heartbeat_age_seconds,
        stale=item.is_stale,
        status=item.status,
        status_reason=item.status_reason,
        status_summary=item.status_summary,
        engine_version=item.version,
        last_upload_at=item.last_ship_at,
        upload_p95_ms=item.ship_latency_p95_ms_1h,
        waiting_uploads=item.spool_pending,
        failed_uploads=item.spool_dead,
        history=MachineHistorySync(
            state=effective_history_import_state(history),
            source_count=inventory.source_count if inventory is not None else None,
            remaining_bytes=progress.remaining_source_bytes if progress is not None else None,
            remaining_records=progress.remaining_records if progress is not None else None,
            acknowledged_records=progress.acknowledged_records if progress is not None else None,
        ),
        update=_update(item.update, engine_version=item.version),
    )


def _parse_datetime(value: Any) -> datetime | None:
    if isinstance(value, datetime):
        parsed = value
    elif isinstance(value, str):
        try:
            parsed = datetime.fromisoformat(value)
        except ValueError:
            return None
    else:
        return None
    return parsed.replace(tzinfo=timezone.utc) if parsed.tzinfo is None else parsed
