"""Machines directory response schemas."""

from __future__ import annotations

from datetime import datetime
from typing import Any
from typing import Literal

from pydantic import ConfigDict
from pydantic import Field

from zerg.utils.time import UTCBaseModel

ArchiveBacklogControlMode = Literal["paused", "trickle", "drain"]

ControlChannelStatus = Literal["connected", "disconnected"]
LaunchBlockedBy = Literal[
    "control_down",
    "no_launch_support",
    "engine_too_old",
    "auth_failed",
    "runtime_unreachable",
    "providers_not_ready",
]


class MachineStatus(UTCBaseModel):
    tone: Literal["live", "attention", "fault", "quiet", "idle", "off"] = Field(
        ..., description="Colour role: fault is reserved for something someone has to repair; ordinary offline is off."
    )
    label: str = Field(..., description='Short status words, e.g. "9 live", "Codex signed out", "Offline".')
    hint: str | None = Field(default=None, description="One line a person can act on, or null.")
    quiet: bool = Field(default=False, description="Offline and nothing started in the window: folded below the list.")


class MachineDirectoryEntry(UTCBaseModel):
    device_id: str = Field(..., description="Canonical device id used for routing")
    machine_name: str = Field(..., description="Display label; may equal device_id")
    online: bool = Field(..., description="True iff the control channel is currently connected")
    control_channel_status: ControlChannelStatus = Field(
        ...,
        description="Primitive live-control channel status: connected or disconnected.",
    )
    supports: list[str] = Field(
        default_factory=list,
        description="Capabilities announced by the Machine Agent on its last hello frame. Empty when offline.",
    )
    control_operations_by_provider: dict[str, list[str]] = Field(
        default_factory=dict,
        description="Live Machine Agent operations by provider, derived from supports[]. Empty when offline.",
    )
    last_seen_at: datetime | None = Field(
        default=None,
        description="Most recent control-channel activity or device-token use; null if never observed.",
    )
    engine_build: str | None = Field(
        default=None,
        description="Engine build string from the last hello frame; null when offline.",
    )
    connected_since: datetime | None = Field(
        default=None,
        description=(
            "When the current control channel connected; null when offline. Paired with "
            "last_seen_at this separates a machine that has held one connection from one "
            "that keeps reconnecting."
        ),
    )
    provider_readiness: dict[str, dict[str, str]] = Field(
        default_factory=dict,
        description=(
            "Per-provider readiness reported by the Machine Agent: state is one of ready, "
            "cli_missing, not_authenticated, unknown, or auth_failed. An auth_failed entry "
            "also carries probe_state and auth_failure_reason, preserving the CLI probe while "
            "warning that the last Console turn was rejected for authentication. Optional "
            "detail, credential_override, and remediation are safe to show. Empty means not "
            "reported -- an offline machine or an older engine -- never that providers are unready."
        ),
    )
    launch: "MachineLaunchProjection" = Field(
        ...,
        description="Canonical Console launch options and defaults for human clients.",
    )
    status: MachineStatus = Field(
        ...,
        description=(
            "Status from directory facts alone (no activity or sync). MachineSummary.status, "
            "which also knows what is live and whether the machine ships, supersedes it."
        ),
    )


class MachineLaunchProviderOption(UTCBaseModel):
    provider: str = Field(..., description="Provider identifier.")


class MachineLaunchUnavailableProvider(UTCBaseModel):
    provider: str = Field(..., description="Provider identifier.")
    reason: Literal["not_authenticated", "cli_missing"] = Field(
        ..., description="Engine readiness state that makes a Console turn fail before any work."
    )
    remediation: str | None = Field(default=None, description="Human instruction, e.g. 'Sign in to codex on this machine'.")


class MachineLaunchProjection(UTCBaseModel):
    blocked_by: LaunchBlockedBy | None = Field(
        default=None,
        description="Reason no Console launch option is available; null when providers is non-empty.",
    )
    providers: list[MachineLaunchProviderOption] = Field(...)
    default_provider: str | None = None
    unavailable_providers: list[MachineLaunchUnavailableProvider] = Field(
        default_factory=list,
        description=(
            "Providers this machine's engine can drive whose readiness says a turn would fail now "
            "(signed out, CLI missing). Never launchable; shown so the user knows what to fix."
        ),
    )


class MachineDirectoryResponse(UTCBaseModel):
    machines: list[MachineDirectoryEntry] = Field(default_factory=list)


class MachineSessionBrief(UTCBaseModel):
    session_id: str
    title: str
    project: str | None = None
    provider: str | None = None
    last_activity_at: datetime | None = None
    activity_state: str | None = Field(default=None, description="Served activity axis: idle, thinking, executing, ...")


class MachineActivityDay(UTCBaseModel):
    date: str = Field(..., description="Local calendar day (YYYY-MM-DD) in the requested UTC offset.")
    total: int
    by_provider: dict[str, int] = Field(..., description="Sessions started that day, by provider.")


class MachineProjectCount(UTCBaseModel):
    project: str
    sessions: int


class MachineActivity(UTCBaseModel):
    sessions_started: int = Field(..., description="Sessions started on this machine inside the window (default timeline visibility).")
    daily: list[MachineActivityDay] = Field(..., description="Exactly `days` entries, oldest first, zero-filled.")
    top_projects: list[MachineProjectCount] = Field(..., description="Up to three projects by sessions started.")
    latest_session: MachineSessionBrief | None = None
    live_count: int = Field(..., description="Sessions on this machine the Timeline shows under Live now (working_set open).")
    live_sessions: list[MachineSessionBrief] = Field(..., description="Up to five, most recent first.")


class MachineHistorySync(UTCBaseModel):
    state: str = Field(..., description="History import state reported by the Machine Agent (current, importing, ...).")
    source_count: int | None = None
    remaining_bytes: int | None = None
    remaining_records: int | None = None
    acknowledged_records: int | None = None


class MachineUpdate(UTCBaseModel):
    state: Literal["current", "available", "restart_pending", "unknown"] = Field(
        ...,
        description="available: a newer release exists. restart_pending: it is installed and waits for the engine to restart. unknown: the Machine Agent has not completed a check.",
    )
    installed_version: str | None = None
    latest_version: str | None = None
    staged_version: str | None = None
    policy: str | None = Field(default=None, description="apply (updates itself), notify (reports only) or off.")
    pinned_version: str | None = None
    blocked_reason: str | None = Field(
        default=None,
        description="Why an available update was not applied: policy_notify, policy_off, non_release_build, macos_app_installed, restart_waiting_for_idle, ...",
    )
    last_error: str | None = None
    checked_at: datetime | None = None


class MachineSync(UTCBaseModel):
    reported_at: datetime = Field(..., description="When the Runtime Host received the latest shipping heartbeat.")
    report_age_seconds: int
    stale: bool
    status: Literal["healthy", "degraded", "broken", "offline", "unknown"]
    status_reason: str = Field(..., description="The machine-health reason code behind status, such as storage_v2_sources_unresolved.")
    status_summary: str
    engine_version: str | None = None
    last_upload_at: datetime | None = None
    upload_p95_ms: int | None = None
    waiting_uploads: int | None = None
    failed_uploads: int | None = None
    history: MachineHistorySync
    update: MachineUpdate | None = Field(default=None, description="Null when the Machine Agent predates update checks.")


class MachineSummary(UTCBaseModel):
    machine: MachineDirectoryEntry
    activity: MachineActivity
    sync: MachineSync | None = Field(default=None, description="Null when no shipping heartbeat is on record in the last 30 days.")
    status: MachineStatus = Field(..., description="The machine's status words and tone, from directory, activity and sync together.")


class MachinesSummaryResponse(UTCBaseModel):
    generated_at: datetime
    days: int
    utc_offset_minutes: int
    first_day: str
    last_day: str
    runtime_host_version: str | None = Field(
        default=None,
        description=(
            "This Runtime Host's own build (as /api/health build reports it, e.g. 0.1.95 (7ac808c0) or 0.1.95-dev+7ac808c0). "
            "Clients compare it with each machine's sync.engine_version by release, never by commit. Null when unknown."
        ),
    )
    machines: list[MachineSummary]


class WorkspaceSuggestion(UTCBaseModel):
    path: str = Field(..., description="Absolute or home-relative working directory on the target machine.")
    label: str = Field(..., description="Display label: the home-relative directory path. Git context is in git_repo and git_branch.")
    git_repo: str | None = Field(default=None, description="Git remote URL of the most-recent session in this cwd.")
    git_branch: str | None = Field(default=None, description="Git branch of the most-recent session in this cwd.")
    score: float = Field(..., description="Frecency score (frequency weighted by recency); higher ranks first.")
    last_used_at: datetime | None = Field(default=None, description="Most recent activity in this cwd on this machine.")
    session_count: int = Field(..., description="Sessions launched in this cwd within the lookback window.")
    device_id: str | None = Field(
        default=None,
        description="Machine that supplied this workspace suggestion; differs from response device_id when borrowed from another machine.",
    )


class WorkspaceSuggestionsResponse(UTCBaseModel):
    device_id: str = Field(..., description="Machine the suggestions are scoped to.")
    workspaces: list[WorkspaceSuggestion] = Field(default_factory=list)


class MachineModel(UTCBaseModel):
    model: str = Field(..., description="Provider model id, exactly as the provider CLI takes it.")
    label: str = Field(..., description="Display name: the provider's own, else a short form of the id ('opus 5.5').")
    source: Literal["machine", "history"] = Field(
        ...,
        description="machine: the provider CLI on device_id lists it. history: Longhouse saw it run.",
    )
    device_id: str = Field(..., description="Machine that listed or last ran it; differs from the response device_id when borrowed.")
    last_used_at: datetime | None = Field(None, description="When Longhouse last saw it run, if it has.")
    upstream_provider: str | None = Field(
        None,
        description="Upstream LLM/billing route when disambiguating (e.g. 'bedrock', 'cursor', 'openrouter').",
    )
    efforts: list[str] = Field(
        default_factory=list,
        description="Ordered reasoning effort levels supported by this model.",
    )
    default_effort: str | None = Field(
        None,
        description="Default reasoning effort level for this model when known.",
    )
    effort_variants: dict[str, str] | None = Field(
        None,
        description="For harnesses with effort baked into model ids (Cursor, Antigravity), maps effort level to wire model id.",
    )


class MachineModelDefault(UTCBaseModel):
    model: str | None = Field(None, description="The id the CLI's config names, when it is one the CLI accepts as --model.")
    label: str = Field(..., description="What the CLI runs when Longhouse sends no model.")
    upstream_provider: str | None = Field(None, description="Upstream LLM/billing route of the configured default, when meaningful.")
    effort: str | None = Field(None, description="Configured default reasoning effort, when the CLI names one.")


class MachineProviderModels(UTCBaseModel):
    provider: str = Field(..., description="Provider CLI the models are for.")
    multi_provider: bool = Field(
        False,
        description="True for harnesses that route across multiple upstream LLM providers (omp, pi, opencode).",
    )
    default: MachineModelDefault | None = Field(
        None, description="What this machine's CLI runs with no model sent; null when the machine has not said."
    )
    default_efforts: list[str] = Field(
        default_factory=list,
        description="Fallback reasoning effort levels supported by this harness (used for custom/unlisted models).",
    )
    default_effort: str | None = Field(
        None,
        description="Default reasoning effort for this harness when not overridden per model.",
    )
    models: list[MachineModel] = Field(default_factory=list, description="Machine rows in provider order, then history rows newest first.")


class MachineModelsResponse(UTCBaseModel):
    device_id: str = Field(..., description="Machine the models are for.")
    providers: list[MachineProviderModels] = Field(
        default_factory=list,
        description="Every provider the machine reported or the owner ran, by provider id. One read serves the whole picker.",
    )


class ArchiveBacklogResponse(UTCBaseModel):
    device_id: str = Field(..., description="Machine whose archive backlog was inspected.")
    archive_repair: dict[str, Any] = Field(default_factory=dict)


class ArchiveBacklogControlRequest(UTCBaseModel):
    model_config = ConfigDict(extra="forbid")

    mode: ArchiveBacklogControlMode = Field(..., description="Archive repair mode to apply on the Machine Agent.")
    lease_seconds: int = Field(
        default=3600,
        ge=60,
        le=86400,
        description="Expiry for trickle/drain control; ignored for paused mode.",
    )
    timeout_secs: int | None = Field(
        default=None,
        ge=1,
        le=60,
        description="Machine-control command timeout.",
    )


class ArchiveBacklogControlResponse(UTCBaseModel):
    device_id: str = Field(..., description="Machine that received the archive control command.")
    command_id: str = Field(..., description="Machine-control command id.")
    result: dict[str, Any] = Field(default_factory=dict)


ImportState = Literal[
    "discovering",
    "running",
    "waiting_for_machine",
    "paused",
    "backpressured",
    "limit_reached",
    "blocked",
    "current",
    "unknown",
]


class MachineImportStatus(UTCBaseModel):
    """One machine's history import, in the words the web and iOS show."""

    device_id: str
    machine_name: str
    state: ImportState = Field(
        ...,
        description=(
            "discovering: the Machine Agent is still listing its history. running: shipping now. "
            "waiting_for_machine: the machine has stopped reporting (asleep or offline), progress resumes when it wakes. "
            "paused: archive import was paused on purpose. backpressured: the host asked it to slow down. "
            "limit_reached: the newest history is imported and the rest stays on the machine, because the tenant's "
            "import budget is spent; new sessions still sync. "
            "blocked: a source file cannot be shipped. current: everything is imported."
        ),
    )
    sessions_found: int | None = Field(default=None, description="Session files the Machine Agent found on this machine.")
    sessions_shipped: int | None = Field(default=None, description="Of those, how many are fully on this host.")
    bytes_total: int | None = None
    bytes_shipped: int | None = None
    bytes_remaining: int | None = None
    percent: float | None = Field(default=None, description="Shipped share of bytes, 0 to 100; null until a byte total is known.")
    rate_bytes_per_second: float | None = Field(default=None, description="Recent shipping rate; null until two reports have been seen.")
    eta_seconds: int | None = Field(default=None, description="Remaining bytes at the recent rate; null when unknown or not moving.")
    last_error: str | None = Field(default=None, description="The latest thing that held the import back, or null.")
    last_seen_at: datetime | None = None
    report_age_seconds: int | None = None


class ImportIndexing(UTCBaseModel):
    """Host-side catch-up after shipping: sessions searchable now, and how many are still queued."""

    indexed_sessions: int
    lagging_sessions: int
    complete: bool
    # Indexing waits because the workspace is near its disk ceiling.
    paused: bool = False


class ImportStatusResponse(UTCBaseModel):
    generated_at: datetime
    active: bool = Field(..., description="True while any machine is still importing, waiting, paused or blocked.")
    machines: list[MachineImportStatus]
    indexing: ImportIndexing | None = Field(
        default=None, description="Null when the search index could not be read; shipping progress above stays valid."
    )
