"""One vocabulary for a machine's state, decided once for every client.

The Machines page, the machine page, the iOS Machines screen and the launch
picker all show the same words and tone. They used to derive them separately
and disagreed (iOS said "Ready" where the web said "Online, idle"). The
contract is control-plane/docs/specs/machines-surface.md.

Three independent axes feed it and none is inferred from another: the live
control connection (`machine.online`, `launch`), what the Timeline shows as
live on that machine (`activity.live_count`), and whether the Machine Agent is
shipping (`sync`). Ordinary offline is gray, never red: red is reserved for a
fault someone has to repair.
"""

from __future__ import annotations

from typing import Any

from zerg.generated.provider_brands import provider_display_name
from zerg.schemas.machines import MachineActivity
from zerg.schemas.machines import MachineDirectoryEntry
from zerg.schemas.machines import MachineStatus
from zerg.schemas.machines import MachineSync

_REPAIR_REASONS = frozenset({"auth_failed", "runtime_unreachable"})
# Where systemd runs user services the repair installs one; elsewhere (WSL by
# default, containers) someone has to keep the Machine Agent running.
SYNC_START_COMMANDS = "longhouse machine repair --repair-service, or keep longhouse-engine connect running where there is no systemd"
_REPAIR_HINT = "Run longhouse local-health on this machine to inspect the fault"
# Faults with a more direct next step than the general health report.
_REPAIR_HINTS_BY_SYNC_REASON = {
    "storage_v2_sources_unresolved": "Some transcripts cannot upload. Run longhouse shipping inspect on this machine to see which",
}


def _sign_in_need(machine: MachineDirectoryEntry) -> tuple[str, str] | None:
    unavailable = machine.launch.unavailable_providers
    signed_out = [item for item in unavailable if item.reason == "not_authenticated"]
    # A missing CLI only matters when it leaves nothing to start sessions with;
    # otherwise it is an agent this person simply does not use.
    missing = [item for item in unavailable if item.reason == "cli_missing"] if not machine.launch.providers else []
    actionable = signed_out or missing
    if actionable:
        verb = "signed out" if signed_out else "not installed"
        if len(actionable) == 1:
            item = actionable[0]
            name = provider_display_name(item.provider, fallback="Unknown")
            fallback = f"Sign in to {name} on {machine.machine_name}" if signed_out else f"Install {name} on {machine.machine_name}"
            return f"{name} {verb}", item.remediation or fallback
        names = sorted(provider_display_name(item.provider, fallback="Unknown") for item in actionable)
        action = "Sign in to" if signed_out else "Install"
        return f"{len(actionable)} agents {verb}", f"{action} {' and '.join(names)} on {machine.machine_name}"

    auth_failed = [(provider, entry) for provider, entry in machine.provider_readiness.items() if entry.get("state") == "auth_failed"]
    if not auth_failed:
        return None
    if len(auth_failed) == 1:
        provider, entry = auth_failed[0]
        name = provider_display_name(provider, fallback="Unknown")
        return f"{name} auth failed", entry.get("remediation") or f"Sign in to {name} on {machine.machine_name}"
    names = sorted(provider_display_name(provider, fallback="Unknown") for provider, _ in auth_failed)
    return f"{len(auth_failed)} agents auth failed", f"Sign in to {' and '.join(names)} on {machine.machine_name}"


def _sync_not_running(
    machine: MachineDirectoryEntry,
    *,
    activity: MachineActivity | None,
    sync_fresh: bool,
    runs_runtime_host: bool,
) -> bool:
    """Sessions came from this machine, but no Machine Agent is shipping from it now.

    Two cases are certain rather than a guess about a laptop that is asleep: a
    machine whose sessions arrived without a Machine Agent ever reporting (a
    one-shot import), and the machine this Runtime Host runs on, which is awake
    because it is serving this request.
    """
    if machine.online or sync_fresh or activity is None:
        return False
    if activity.latest_session is None and activity.sessions_started == 0:
        return False
    never_reported = machine.last_seen_at is None
    return never_reported or runs_runtime_host


def machine_status(
    machine: MachineDirectoryEntry,
    *,
    activity: MachineActivity | None = None,
    sync: MachineSync | None = None,
    runs_runtime_host: bool = False,
) -> MachineStatus:
    """The status line for one machine.

    `activity` is None for a directory-only read (the launch picker). Without it
    a connected machine reads "Ready" or "Online", never idle: nothing was
    measured that could say it is idle. `runs_runtime_host` marks the machine
    this Runtime Host itself runs on.
    """

    live = activity.live_count if activity is not None else 0
    started = activity.sessions_started if activity is not None else 0
    blocked = machine.launch.blocked_by
    sync_fresh = sync is not None and not sync.stale

    # Repair comes first: a live session does not hide a broken shipping or
    # control path someone has to fix.
    if blocked in _REPAIR_REASONS:
        return MachineStatus(tone="fault", label="Needs repair", hint=_REPAIR_HINT)
    if sync_fresh and sync.status == "broken":
        return MachineStatus(tone="fault", label="Needs repair", hint=_REPAIR_HINTS_BY_SYNC_REASON.get(sync.status_reason, _REPAIR_HINT))
    if machine.online:
        need = _sign_in_need(machine)
        if live > 0:
            return MachineStatus(tone="live", label=f"{live} live", hint=need[1] if need else None)
        if need is not None:
            return MachineStatus(tone="attention", label=need[0], hint=need[1])
        if blocked == "providers_not_ready":
            return MachineStatus(
                tone="attention",
                label="Providers not ready",
                hint="Sign in to a provider on this machine",
            )
        if blocked == "engine_too_old":
            return MachineStatus(tone="attention", label="Update required", hint="Update Longhouse on this machine")
        if blocked == "no_launch_support":
            return MachineStatus(tone="attention", label="Can't start sessions")
        if activity is None:
            return MachineStatus(tone="live", label="Ready" if machine.launch.providers else "Online")
        return MachineStatus(tone="idle", label="Online, idle")
    if live > 0:
        return MachineStatus(tone="live", label=f"{live} live")
    if sync_fresh:
        return MachineStatus(tone="quiet", label="Sync only")
    if _sync_not_running(machine, activity=activity, sync_fresh=sync_fresh, runs_runtime_host=runs_runtime_host):
        return MachineStatus(
            tone="attention",
            label="Sync not running",
            hint=f"New sessions on {machine.machine_name} are not syncing. Start sync there: {SYNC_START_COMMANDS}",
        )
    return MachineStatus(tone="off", label="Offline", quiet=activity is not None and started == 0)


def directory_entry_response(raw: dict[str, Any]) -> MachineDirectoryEntry:
    """Build a served directory entry with its directory-only status."""

    entry = MachineDirectoryEntry.model_validate({**raw, "status": {"tone": "off", "label": "Offline"}})
    return entry.model_copy(update={"status": machine_status(entry)})
