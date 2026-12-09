"""Agent heartbeat ingest endpoint.

Receives periodic health check payloads from running engine daemons.
Stores latest heartbeat per device_id, retaining 30 days of history.

Authentication: same X-Agents-Token / device token as the ingest endpoint.
"""

from __future__ import annotations

import gzip
import io
import json
import logging
import os
import random
import re
import time
import zlib
from dataclasses import dataclass
from dataclasses import field
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from typing import Any
from typing import Literal
from typing import Optional
from uuid import UUID

from fastapi import APIRouter
from fastapi import Depends
from fastapi import HTTPException
from fastapi import Request
from fastapi import Response
from fastapi import status
from fastapi.encoders import jsonable_encoder
from fastapi.exceptions import RequestValidationError
from fastapi.responses import JSONResponse
from fastapi.routing import APIRoute
from pydantic import BaseModel
from pydantic import Field
from pydantic import ValidationError
from pydantic import field_validator
from pydantic import model_validator
from sqlalchemy.orm import Session

from zerg.auth.caller import caller_principal
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.catalogd.fact_reducer import MAX_RAW_LOCATOR_BYTES as REDUCER_MAX_RAW_LOCATOR_BYTES
from zerg.catalogd.fact_reducer import MAX_VALUE_JSON_BYTES as REDUCER_MAX_VALUE_JSON_BYTES
from zerg.config import get_settings
from zerg.database import catalog_db_dependency
from zerg.database import live_store_configured
from zerg.dependencies.agents_auth import verify_agents_caller
from zerg.dependencies.request_db import no_request_db
from zerg.generated.provider_brands import ManagedProviderId
from zerg.machine_evidence import MAX_MACHINE_EVIDENCE_BYTES
from zerg.machine_evidence import canonical_value_json
from zerg.machine_evidence import machine_evidence_bytes
from zerg.machine_evidence import validate_machine_evidence_fact
from zerg.machine_evidence import validate_machine_evidence_identities
from zerg.machine_evidence import validate_machine_evidence_identity
from zerg.metrics import agents_heartbeat_payload_bytes
from zerg.metrics import agents_heartbeat_rejected_total
from zerg.metrics import agents_heartbeat_requests_total
from zerg.metrics import agents_heartbeat_write_seconds
from zerg.metrics import agents_machine_evidence_dropped_total
from zerg.models.agents import AgentSession
from zerg.models.device_token import DeviceToken
from zerg.provider_contract.managed_provider_contracts import factory_provider_names
from zerg.routers.backpressure import catalog_backpressure_headers
from zerg.schemas.history_import import HistoryImportSnapshot
from zerg.services.agent_heartbeat_health import DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
from zerg.services.agents.kernel_capabilities import project_session_capabilities
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.machine_identity import resolve_machine_id
from zerg.services.session_kernel_projection import project_provider_session_id
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_runtime import load_runtime_state_map
from zerg.services.write_serializer import WriteQueueTimeoutError
from zerg.utils.time import UTCBaseModel
from zerg.utils.time import normalize_utc

logger = logging.getLogger(__name__)
_catalog_db_dependency = catalog_db_dependency()

MAX_HEARTBEAT_DECODED_BYTES = 8 * 1024 * 1024
_HEARTBEAT_DISPATCH_MAX_AGE_SECONDS = 5.0
_HEARTBEAT_RESPONSE_HEADERS = {
    "X-Longhouse-Request-Encodings": "gzip",
    "X-Longhouse-Machine-Fresh-Horizon": str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS),
}


def _heartbeat_stage_ms(request: Request, stage: str) -> float | None:
    timing = getattr(request.state, "heartbeat_timing", {})
    value = timing.get(f"{stage}_ms")
    return round(value, 1) if isinstance(value, (int, float)) else None


def _log_heartbeat_timing(request: Request, status_code: int | None) -> None:
    timing = getattr(request.state, "heartbeat_timing", {})
    started_at = getattr(request.state, "heartbeat_timing_started_at", time.monotonic())
    total_ms = (time.monotonic() - started_at) * 1000
    skipped = timing.get("write_skipped")
    sampled = total_ms <= 500 and random.randrange(50) == 0
    if total_ms <= 500 and not sampled and not skipped:
        return

    event = {
        "event": "heartbeat_request_timing",
        "status_code": status_code,
        "content_encoding": request.headers.get("Content-Encoding", "identity").lower(),
        "body_read_ms": _heartbeat_stage_ms(request, "body_read"),
        "gzip_decode_ms": _heartbeat_stage_ms(request, "gzip_decode"),
        "json_parse_validation_ms": _heartbeat_stage_ms(request, "json_parse_validation"),
        "auth_resolve_ms": _heartbeat_stage_ms(request, "auth_resolve"),
        "evidence_validation_ms": _heartbeat_stage_ms(request, "evidence_validation"),
        "retention_copy_build_ms": _heartbeat_stage_ms(request, "retention_copy_build"),
        "catalogd_rpc_ms": _heartbeat_stage_ms(request, "catalogd_rpc"),
        "total_ms": round(total_ms, 1),
        "wire_bytes": timing.get("wire_bytes"),
        "decoded_bytes": timing.get("decoded_bytes"),
        "evidence_rows": timing.get("evidence_rows"),
        "write_skipped": skipped,
        "sampled": sampled and total_ms <= 500,
    }
    logger.info("heartbeat_request_timing %s", json.dumps(event, separators=(",", ":")))


class HeartbeatRoute(APIRoute):
    """Add heartbeat capability headers and request-level timing around dependencies."""

    def get_route_handler(self):
        handler = super().get_route_handler()

        async def timed_handler(request: Request) -> Response:
            request.state.heartbeat_timing_started_at = time.monotonic()
            request.state.heartbeat_timing = {}
            response: Response | None = None
            try:
                response = await handler(request)
            except HTTPException as exc:
                response = JSONResponse(
                    status_code=exc.status_code,
                    content=jsonable_encoder({"detail": exc.detail}),
                    headers=exc.headers,
                )
            except RequestValidationError as exc:
                response = JSONResponse(
                    status_code=status.HTTP_422_UNPROCESSABLE_ENTITY,
                    content=jsonable_encoder({"detail": exc.errors()}),
                )
            except Exception:
                logger.exception("Unhandled heartbeat request failure")
                response = Response(
                    content="Internal Server Error",
                    status_code=status.HTTP_500_INTERNAL_SERVER_ERROR,
                    media_type="text/plain",
                )
            finally:
                _log_heartbeat_timing(request, response.status_code if response is not None else None)
            assert response is not None
            response.headers.update(_HEARTBEAT_RESPONSE_HEADERS)
            return response

        return timed_handler


router = APIRouter(prefix="/agents", tags=["agents"], route_class=HeartbeatRoute)


# The response acknowledges liveness independently from the bulk evidence it
# carried. Keep these wire values aligned with catalogd's
# ``shadow_reducer.status`` values; ``rejected`` is reserved for evidence
# refused before the catalog RPC (shape, typed validation, or a route budget).
_MACHINE_EVIDENCE_ACK_HEADER = "X-Longhouse-Machine-Evidence"
# Which facts the route refused, grouped, so the machine can say why without
# anyone reading the tenant's logs. Compact JSON, bounded below.
_MACHINE_EVIDENCE_REFUSED_HEADER = "X-Longhouse-Machine-Evidence-Refused"
_MAX_REFUSAL_GROUPS = 8
_MAX_REFUSAL_REASON_CHARS = 160
_MACHINE_EVIDENCE_DISPOSITIONS = frozenset(
    {
        "applied",
        "partial",
        "disabled",
        "failed",
        "no_evidence",
        "oversize_evidence",
        "rejected",
        "unknown",
        "unsupported_schema",
    }
)


# ``raw_json`` is meant to be a bounded forensic copy, but it was only bounded
# by catalogd's 512 KiB refusal. These two keys are per-session arrays, so they
# grow with how busy a machine is: they are 9.6 KB of a 20 KB heartbeat today
# and were far larger historically. Every other key is a fixed set of scalars
# and small maps. Dropping these two is what makes the copy actually bounded.
#
# Nothing reads them back. The two readers of this column are catalogd's
# machine-health projection (``_MACHINE_HEALTH_RAW_FIELDS``, ``store.py``) and
# ``services/transport_health.py``; session state is materialized into its own
# tables at ingest.
_UNBOUNDED_HEARTBEAT_FIELDS = ("sessions", "managed_sessions")

# The reader projects to 32 KiB (``_MACHINE_HEALTH_RAW_MAX_BYTES``), so storing
# more than that can never reach anyone. Anything still over the cap falls back
# to exactly what the readers consume rather than being truncated into invalid
# JSON or refused -- a refused heartbeat reports the machine offline.
_RETAINED_HEARTBEAT_MAX_BYTES = 32 * 1024
_HEARTBEAT_READER_FIELDS = (
    "archive_backlog",
    "history_import",
    "resource_usage",
    "shipping_progress",
    "storage_v2_outbox",
    "runtime_event_outbox",
    "managed_launch_recovery",
    "update",
    "last_ship_at",
    "last_ship_result",
    "last_ship_error_kind",
    "last_ship_error_message",
    "last_ship_http_status",
    "ship_attempts_10m",
    "ship_successes_10m",
    "ship_rate_limited_10m",
    "ship_server_errors_10m",
    "ship_retryable_client_errors_10m",
    "ship_connect_errors_10m",
)


def _retained_heartbeat_evidence(payload: dict) -> dict:
    """Bound the retained forensic copy of a heartbeat payload.

    Absence is meaningful downstream and survives both paths:
    ``_shipping_progress_from_payload`` reports ``valid=False`` for a missing
    ``shipping_progress`` rather than reading it as zero, and ``history_import``
    is already popped upstream when the sender did not set it. So a key is
    emitted only when the payload carried it.
    """
    retained = {key: value for key, value in payload.items() if key not in _UNBOUNDED_HEARTBEAT_FIELDS}
    if len(json.dumps(retained).encode("utf-8")) <= _RETAINED_HEARTBEAT_MAX_BYTES:
        return retained
    return {field: payload[field] for field in _HEARTBEAT_READER_FIELDS if field in payload}


MANAGED_SESSION_LEASE_SOURCE = "engine_attached_lease"
UNMANAGED_PROCESS_SNAPSHOT_SOURCE = "engine_process_snapshot"
DEFAULT_MANAGED_SESSION_LEASE_TTL_MS = 15 * 60 * 1000
MAX_MANAGED_SESSION_LEASE_TTL_MS = 60 * 60 * 1000
MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY = 2_048
MAX_REDUCER_EVIDENCE_FACTS = 256
MANAGED_SESSION_LEASE_STATES = {"attached", "detached", "degraded"}
# Metric label bucketing only (see _managed_lease_provider_label). Derived so a
# provider cannot ship first-tier and have its leases reported as "other",
# which is what happened to Cursor for 31 days.
MANAGED_SESSION_LEASE_PROVIDERS = factory_provider_names(include_maintenance=True)
CODEX_ROLLOUT_ID_RE = re.compile(r"^rollout-\d{4}-\d{2}-\d{2}T\d{2}-\d{2}-\d{2}-(.+)$")
# One Codex phase freshness window. A complete process snapshot can close
# unbound sessions only after their last phase/progress signal is no longer
# current.
# Named policy, NOT derived from the provider contract: this gates closing a
# Shadow session because it is absent from a "complete" process snapshot, so it
# may only contain providers the engine's scanner can actually see. Adding a
# provider the engine cannot observe would close every live session of that
# provider after the grace period.
#
# Authority is engine/src/unmanaged_bindings.rs
# (provider_from_argv0_basename / provider_from_node_script). OpenCode is
# emitted there and was missing here for 87 days, so unmanaged OpenCode
# sessions were observed and never closed. Cursor is deliberately absent: the
# engine has no cursor branch and cursor transcripts live in SQLite rather than
# per-session files, so absence from a snapshot is not evidence its process is
# gone. Closing that gap is engine work, tracked separately.
MISSING_UNBOUND_UNMANAGED_PROVIDERS = {"claude", "codex", "antigravity", "opencode", "pi", "omp"}
UNMANAGED_PROCESS_SNAPSHOT_UNCOVERED_PROVIDERS = {"cursor"}
UNBOUND_UNMANAGED_CLOSE_GRACE = timedelta(seconds=90)
_HOT_HEARTBEAT_QUEUE_TIMEOUT_SECONDS = 2.0
_HEARTBEAT_BOOKKEEPING_EXEC_TIMEOUT_SECONDS = 5.0
_TRUTHY_ENV = {"1", "true", "yes", "on"}


_settings = get_settings()
_heartbeat_db_dependency = (
    _catalog_db_dependency
    if _settings.testing or os.getenv("TESTING", "").strip().lower() in _TRUTHY_ENV or not live_store_configured()
    else no_request_db
)


class UnmanagedSessionBindingIn(UTCBaseModel):
    """One row of Rust engine's unmanaged-session pid/cwd scan.

    All fields except
    machine_id, provider, provider_session_id, and observed_at are
    tolerant of absence so the engine can ship partial observations
    (e.g. file-only, no process yet) without breaking heartbeat ingest.
    """

    machine_id: str = Field(..., max_length=255)
    provider: str = Field(..., max_length=64)
    provider_session_id: str = Field(..., max_length=255)
    source_path: str | None = Field(None, max_length=1024)
    source_inode: int | None = None
    source_device: int | None = None
    pid: int | None = None
    process_start_time: datetime | None = None
    cwd: str | None = Field(None, max_length=1024)
    source_offset: int | None = None
    source_mtime: datetime | None = None
    observed_at: datetime


class ManagedSessionLeaseIn(UTCBaseModel):
    session_id: UUID
    provider: str = Field(..., max_length=64)
    machine_id: str | None = Field(None, max_length=255)
    sequence: int = Field(..., ge=0)
    state: str = Field(..., max_length=32)
    bridge_status: str | None = Field(None, max_length=64)
    thread_subscription_status: str | None = Field(None, max_length=64)
    observed_at: datetime | None = None
    lease_ttl_ms: int = Field(DEFAULT_MANAGED_SESSION_LEASE_TTL_MS, ge=1, le=MAX_MANAGED_SESSION_LEASE_TTL_MS)


class ProcessEvidenceIn(UTCBaseModel):
    authority_class: Literal["exact_process_identity"] | None = None
    provider: str = Field(..., max_length=64)
    session_id: str | None = Field(None, max_length=255)
    provider_session_id: str | None = Field(None, max_length=255)
    role: Literal["provider", "bridge", "app_server", "launcher"]
    pid: int | None = Field(None, ge=1)
    # Opaque platform-native process identity, not necessarily RFC3339.
    process_start_time: str | None = Field(None, max_length=255)
    boot_id: str | None = Field(None, max_length=255)
    cwd: str | None = Field(None, max_length=1024)
    alive: bool
    source: str = Field(..., max_length=64)
    observed_at: datetime


class RunEvidenceIn(UTCBaseModel):
    authority_class: Literal["exact_process_exit"] | None = None
    provider: str = Field(..., max_length=64)
    session_id: str = Field(..., min_length=1, max_length=255)
    run_id: str = Field(..., min_length=1, max_length=255)
    state: Literal["ended"]
    end_reason: Literal["process_gone"]
    process_role: Literal["provider", "app_server", "launcher"]
    pid: int = Field(..., ge=1)
    process_start_time: str = Field(..., min_length=1, max_length=255)
    boot_id: str = Field(..., min_length=1, max_length=255)
    source: str = Field(..., min_length=1, max_length=64)
    observed_at: datetime


class ActivityEvidenceIn(UTCBaseModel):
    authority_class: Literal["provider_runtime"] | None = None
    provider: str = Field(..., max_length=64)
    session_id: str = Field(..., max_length=255)
    run_id: str | None = Field(None, min_length=1, max_length=255)
    kind: str = Field(..., max_length=32)
    raw_kind: str = Field(..., max_length=64)
    tool_name: str | None = Field(None, max_length=128)
    detail: str | None = Field(None, max_length=255)
    source: str = Field(..., max_length=64)
    observed_at: datetime
    valid_until: datetime
    raw_locator: str | None = Field(None, max_length=1024)
    reason_codes: list[str] = Field(default_factory=list, max_length=32)


class ControlEvidenceIn(UTCBaseModel):
    authority_class: Literal["provider_control"] | None = None
    # Managed launch identities, not process names, authorize these claims.
    provider: ManagedProviderId
    session_id: str = Field(..., max_length=255)
    connection_id: str | None = Field(None, min_length=1, max_length=255)
    lease_generation: str | None = Field(None, min_length=1, max_length=255)
    run_id: str | None = Field(None, min_length=1, max_length=255)
    granted_operations: list[Literal["send_input", "interrupt", "terminate", "tail_output", "resume"]] = Field(
        default_factory=list, max_length=5
    )
    provider_session_id: str | None = Field(None, max_length=255)
    ownership: Literal["managed"]
    state: Literal["attached", "detached", "degraded"]
    # Whether a human terminal is attached right now. Independent of `state`: a
    # bridge can hold a healthy control path with no terminal on it. None means
    # the provider cannot observe attachment, which is not the same as
    # observing that nothing is attached.
    terminal_attached: bool | None = None
    bridge_status: str | None = Field(None, max_length=64)
    thread_subscription_status: str | None = Field(None, max_length=64)
    lease_ttl_ms: int = Field(..., ge=1, le=MAX_MANAGED_SESSION_LEASE_TTL_MS)
    source: str = Field(..., max_length=64)
    observed_at: datetime


class TranscriptEvidenceIn(UTCBaseModel):
    authority_class: Literal["source_cursor"] | None = None
    provider: str = Field(..., max_length=64)
    session_id: str | None = Field(None, max_length=255)
    provider_session_id: str = Field(..., max_length=255)
    source_path: str | None = Field(None, max_length=1024)
    source_inode: int | None = Field(None, ge=0)
    source_device: int | None = Field(None, ge=0)
    source_offset: int | None = Field(None, ge=0)
    source_mtime: datetime | None = None
    source: str = Field(..., max_length=64)
    observed_at: datetime


class ProcessSnapshotScopeIn(UTCBaseModel):
    scope: Literal["managed_state_files", "unmanaged_provider_processes"]
    complete: bool
    captured_at: datetime
    machine_boot_id: str | None = Field(None, max_length=255)
    source: str = Field(..., max_length=64)
    failure_reason: str | None = Field(None, max_length=255)


class ReadinessEvidenceIn(UTCBaseModel):
    authority_class: Literal["operation_proof"] | None = None
    provider: Literal["antigravity"]
    session_id: str = Field(..., max_length=255)
    operation: Literal["send_input"]
    hook_installed: bool
    recent_hook_observed: bool
    claim_observed: bool
    response_observed: bool
    continuation_observed: bool
    hook_event: str | None = Field(None, max_length=64)
    hook_observed_at: datetime | None = None
    claim_message_id: str | None = Field(None, max_length=255)
    claimed_at: datetime | None = None
    response_event: str | None = Field(None, max_length=64)
    response_at: datetime | None = None
    response_status: str | None = Field(None, max_length=32)
    observed_at: datetime
    valid_until: datetime
    source: str = Field(..., max_length=64)
    raw_locator: str | None = Field(None, max_length=1024)
    reason_codes: list[str] = Field(default_factory=list, max_length=32)


class ContinuationEvidenceIn(UTCBaseModel):
    authority_class: Literal["retained_launch_contract"] | None = None
    provider: Literal["codex", "claude", "cursor", "opencode", "pi", "omp", "antigravity"]
    session_id: str = Field(..., min_length=1, max_length=255)
    provider_session_id: str | None = Field(None, min_length=1, max_length=255)
    cwd: str | None = Field(None, min_length=1, max_length=1024)
    contract_state: Literal["valid", "invalid"]
    unavailable_reason: (
        Literal[
            "contract_invalid",
            "workspace_missing",
            "provider_incompatible",
            "provider_state_missing",
            "execution_owner_alive",
            "owner_unverifiable",
        ]
        | None
    ) = None
    observed_at: datetime
    valid_until: datetime
    source: Literal["managed_resume_contract_scan"]
    raw_locator: str = Field(..., min_length=1, max_length=1024)


class EvidenceIdentityIn(UTCBaseModel):
    fact_family: Literal["run", "process", "activity", "control", "transcript", "readiness", "continuation"]
    fact_index: int = Field(..., ge=0, le=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY - 1)
    subject_key: str = Field(..., min_length=1, max_length=1024)
    source: str = Field(..., min_length=1, max_length=64)
    source_epoch: str | None = Field(None, min_length=1, max_length=255)
    source_seq: int | None = Field(None, ge=0)
    sequenced: bool
    dedupe_key: str = Field(..., pattern=r"^[0-9a-f]{64}$")
    evidence_hash: str = Field(..., pattern=r"^[0-9a-f]{64}$")


class MachineEvidenceIn(UTCBaseModel):
    schema_version: Literal[1, 2, 3]
    observed_at: datetime
    identities: list[EvidenceIdentityIn] = Field(default_factory=list, max_length=MAX_REDUCER_EVIDENCE_FACTS)
    run: list[RunEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    process: list[ProcessEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    activity: list[ActivityEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    control: list[ControlEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    transcript: list[TranscriptEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    process_snapshot_scopes: list[ProcessSnapshotScopeIn] = Field(default_factory=list, max_length=16)
    readiness: list[ReadinessEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)
    continuation: list[ContinuationEvidenceIn] = Field(default_factory=list, max_length=MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY)

    @model_validator(mode="after")
    def validate_reducer_identities(self) -> MachineEvidenceIn:
        if self.schema_version == 1:
            if self.identities:
                raise ValueError("machine evidence schema v1 cannot include reducer identities")
            return self
        # Rust omits absent Option fields before hashing typed facts.
        validate_machine_evidence_identities(self.model_dump(mode="json", exclude_none=True))
        return self


_EVIDENCE_FAMILY_MODELS: dict[str, type[UTCBaseModel]] = {
    "run": RunEvidenceIn,
    "process": ProcessEvidenceIn,
    "activity": ActivityEvidenceIn,
    "control": ControlEvidenceIn,
    "transcript": TranscriptEvidenceIn,
    "readiness": ReadinessEvidenceIn,
    "continuation": ContinuationEvidenceIn,
}


class ResolvedWorkspaceIn(UTCBaseModel):
    cwd: str | None = Field(None, max_length=1024)
    label: str | None = Field(None, max_length=255)
    branch: str | None = Field(None, max_length=255)


class ResolvedProcessIn(UTCBaseModel):
    pid: int | None = None
    # Process start identity is opaque: managed scanners use platform-native
    # `ps lstart` strings as well as RFC3339 values. Treating it as a timestamp
    # rejects valid heartbeats and loses the PID-reuse boundary.
    process_start_time: str | None = Field(None, max_length=255)
    boot_id: str | None = Field(None, max_length=255)
    started_at: datetime | None = None


class ResolvedBridgeIn(UTCBaseModel):
    bridge_pid: int | None = None
    app_server_pid: int | None = None
    ws_url: str | None = Field(None, max_length=1024)
    heartbeat_at: datetime | None = None
    status: str | None = Field(None, max_length=64)
    thread_subscription_status: str | None = Field(None, max_length=64)
    launch_mode: str | None = Field(None, max_length=64)
    ui_attached: bool | None = None
    ui_presence: str | None = Field(None, max_length=64)


class ResolvedEvidenceIn(UTCBaseModel):
    process_observed: bool = False
    transcript_observed: bool = False
    bridge_state: str | None = Field(None, max_length=64)
    hook_seen_at: datetime | None = None
    join_keys: list[str] = Field(default_factory=list)


class ResolvedLocalSessionIn(UTCBaseModel):
    session_id: UUID | None = None
    provider: str = Field(..., max_length=64)
    provider_session_id: str | None = Field(None, max_length=255)
    control_path: str = Field(..., max_length=32)
    state: str = Field(..., max_length=32)
    phase: str | None = Field(None, max_length=32)
    tool_name: str | None = Field(None, max_length=128)
    phase_observed_at: datetime | None = None
    last_activity_at: datetime | None = None
    workspace: ResolvedWorkspaceIn = Field(default_factory=ResolvedWorkspaceIn)
    process: ResolvedProcessIn = Field(default_factory=ResolvedProcessIn)
    bridge: ResolvedBridgeIn = Field(default_factory=ResolvedBridgeIn)
    evidence: ResolvedEvidenceIn = Field(default_factory=ResolvedEvidenceIn)
    reason_codes: list[str] = Field(default_factory=list)


class ShippingProgressIn(BaseModel):
    """Engine's shipping-progress snapshot.

    The daemon always sends this complete object; ``None`` keeps heartbeats
    from older engines compatible while preserving absence as unknown health
    evidence.
    """

    pending_work: bool
    stalled: bool
    seconds_without_progress: int
    observed_at: str


class HeartbeatIn(BaseModel):
    """Payload from the engine daemon."""

    version: Optional[str] = None
    daemon_pid: Optional[int] = None
    last_ship_at: Optional[str] = None  # RFC3339 last successful ship or None
    last_ship_attempt_at: Optional[str] = None  # RFC3339 last ship attempt or None
    last_ship_result: Optional[str] = None
    last_ship_latency_ms: Optional[int] = None
    last_ship_http_status: Optional[int] = None
    last_ship_error_kind: Optional[str] = None
    last_ship_error_message: Optional[str] = None
    spool_pending_count: int = 0
    shipping_progress: ShippingProgressIn | None = None
    spool_dead_count: int = 0
    archive_backlog: dict[str, object] = Field(default_factory=dict)
    storage_v2_outbox: dict[str, object] = Field(default_factory=dict)
    runtime_event_outbox: dict[str, object] = Field(default_factory=dict)
    managed_launch_recovery: dict[str, object] = Field(default_factory=dict)
    adaptive_backlog_limiter: dict[str, object] | None = None
    ship_scheduler: dict[str, object] | None = None
    # Native-pair update state. Absent from engines that predate the update
    # check; None means "this machine has not reported", never "up to date".
    update: dict[str, object] | None = None
    # Best-effort process sample; older engines omit it.
    resource_usage: dict[str, object] | None = None
    history_import: HistoryImportSnapshot | None = None
    parse_error_count_1h: int = 0
    ship_attempts_1h: int = 0
    ship_successes_1h: int = 0
    ship_rate_limited_1h: int = 0
    ship_server_errors_1h: int = 0
    ship_payload_rejections_1h: int = 0
    ship_payload_too_large_1h: int = 0
    ship_retryable_client_errors_1h: int = 0
    ship_connect_errors_1h: int = 0
    ship_latency_p50_ms_1h: Optional[int] = None
    ship_latency_p95_ms_1h: Optional[int] = None
    ship_attempts_10m: int = 0
    ship_successes_10m: int = 0
    ship_rate_limited_10m: int = 0
    ship_server_errors_10m: int = 0
    ship_retryable_client_errors_10m: int = 0
    ship_connect_errors_10m: int = 0
    ship_lanes: dict[str, object] = Field(default_factory=dict)
    events_per_sec_ewma_10s: Optional[float] = None
    bytes_per_sec_ewma_10s: Optional[float] = None
    disk_free_bytes: int = 0
    is_offline: bool = False
    managed_sessions: list[ManagedSessionLeaseIn] = Field(default_factory=list)
    # Phase 5 of session-liveness-honesty: unmanaged pid/cwd/source bindings.
    # Optional — older engines don't send this. See UnmanagedSessionBindingIn.
    unmanaged_session_bindings: list[UnmanagedSessionBindingIn] = Field(default_factory=list)
    # Phase 2 typed observation envelope. Validation + raw retention only;
    # legacy session arrays remain reducer authority during shadow comparison.
    # Opaque until something is going to use it, and deliberately any JSON
    # value: shape, self-consistency, and size are settled by
    # `_accepted_machine_evidence`, which drops what it cannot use instead of
    # refusing the heartbeat that carried it. A type here would put a 422 in
    # front of that decision and silence the machine instead.
    machine_evidence: Any = None
    # Canonical engine-resolved local session snapshot. When present, server
    # ingest prefers this over legacy managed/unmanaged arrays for identity.
    sessions: list[ResolvedLocalSessionIn] = Field(default_factory=list)
    # Stable digest/sequence over canonical session identity/control fields.
    # Older engines omit these, which forces the full compatibility path.
    sessions_digest: str | None = Field(None, max_length=128)
    sessions_sequence: int | None = None

    @field_validator("history_import", mode="before")
    @classmethod
    def normalize_history_import(cls, value: object) -> HistoryImportSnapshot | None:
        if value is None:
            return None
        try:
            return HistoryImportSnapshot.model_validate(value)
        except ValueError:
            return HistoryImportSnapshot.unavailable()


def _heartbeat_openapi_request_schema() -> dict[str, Any]:
    """Inline Pydantic's local definitions for the operation-level OpenAPI schema."""

    schema = HeartbeatIn.model_json_schema()
    definitions = schema.pop("$defs", {})

    def inline(value: Any) -> Any:
        if isinstance(value, dict):
            reference = value.get("$ref")
            if isinstance(reference, str) and reference.startswith("#/$defs/"):
                definition_name = reference.removeprefix("#/$defs/")
                expanded = inline(definitions[definition_name])
                siblings = {key: child for key, child in value.items() if key != "$ref"}
                return {**expanded, **inline(siblings)}
            return {key: inline(child) for key, child in value.items()}
        if isinstance(value, list):
            return [inline(child) for child in value]
        return value

    return inline(schema)


_HEARTBEAT_RETENTION_FIELDS = frozenset(HeartbeatIn.model_fields) - {
    "machine_evidence",
    "sessions",
    "managed_sessions",
}


def _decode_heartbeat_body(raw_body: bytes, content_encoding: str) -> bytes:
    """Bound gzip expansion while leaving legacy identity-body handling unchanged."""

    encoding = content_encoding.strip().lower() or "identity"
    if encoding == "identity":
        return raw_body
    if encoding != "gzip":
        raise HTTPException(
            status_code=status.HTTP_415_UNSUPPORTED_MEDIA_TYPE,
            detail="Unsupported heartbeat content encoding",
        )
    try:
        with gzip.GzipFile(fileobj=io.BytesIO(raw_body)) as stream:
            decoded = stream.read(MAX_HEARTBEAT_DECODED_BYTES + 1)
    except (EOFError, OSError, zlib.error) as exc:
        raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail="Corrupt gzip heartbeat body") from exc
    if len(decoded) > MAX_HEARTBEAT_DECODED_BYTES:
        raise HTTPException(
            status_code=status.HTTP_413_CONTENT_TOO_LARGE,
            detail="Heartbeat body exceeds the decoded size limit",
        )
    return decoded


def _machine_evidence_row_count(evidence: object) -> int:
    if not isinstance(evidence, dict):
        return 0
    return sum(
        len(rows)
        for family in ("run", "process", "activity", "control", "transcript", "readiness", "continuation")
        if isinstance((rows := evidence.get(family)), list)
    )


def _drop_oversized_machine_evidence(*, device_id: str, size: int) -> tuple[str, None]:
    agents_machine_evidence_dropped_total.labels(reason="oversize").inc()
    logger.warning(
        "Dropping oversized machine evidence device=%s bytes=%d budget=%d",
        device_id,
        size,
        MAX_MACHINE_EVIDENCE_BYTES,
    )
    return "oversize_evidence", None


@dataclass(frozen=True, slots=True)
class _EvidenceRefusal:
    family: str
    provider: str | None
    source: str | None
    reason: str


@dataclass(slots=True)
class _EvidenceAdmission:
    """What the route will hand catalogd, and what it refused on the way."""

    disposition: str | None
    evidence: dict | None
    refusals: list[_EvidenceRefusal] = field(default_factory=list)


_EVIDENCE_FAMILIES = ("run", "process", "activity", "control", "transcript", "readiness", "continuation")


def _bounded_reason(reason: str) -> str:
    return (reason.splitlines() or ["invalid"])[0][:_MAX_REFUSAL_REASON_CHARS]


def _fact_refusal(family: str, row: object, reason: str) -> _EvidenceRefusal:
    provider = row.get("provider") if isinstance(row, dict) else None
    source = row.get("source") if isinstance(row, dict) else None
    return _EvidenceRefusal(
        family=family,
        provider=provider[:64] if isinstance(provider, str) else None,
        source=source[:64] if isinstance(source, str) else None,
        reason=_bounded_reason(reason),
    )


def _admit_machine_evidence_facts(evidence: dict) -> tuple[dict, list[_EvidenceRefusal]]:
    """Drop the facts and identities that fail validation; keep the rest.

    The envelope (schema version, scopes, list bounds) is all-or-nothing and is
    checked by the caller. Facts are independent observations, so one a newer
    engine labels in a way this host does not accept costs only that fact: on
    2026-11-17 one Antigravity exit fact discarded every family for every
    provider on a machine for 12 hours. Surviving identities are re-pointed at
    their facts' new positions; the evidence hash covers fact content, not
    position, so re-indexing cannot change what an identity attests.
    """

    schema_version = evidence.get("schema_version")
    refusals: list[_EvidenceRefusal] = []
    admitted: dict = dict(evidence)
    checked_families: dict[str, list | None] = {}
    new_index: dict[tuple[str, int], int] = {}
    for family in _EVIDENCE_FAMILIES:
        rows = evidence.get(family)
        if not isinstance(rows, list):
            checked_families[family] = rows
            continue
        model = _EVIDENCE_FAMILY_MODELS[family]
        kept_raw: list = []
        # Position-preserving view for identity checks: a refused fact is None,
        # so an identity pointing at it fails as "fact must be an object".
        checked: list = []
        for index, row in enumerate(rows):
            try:
                normalized = model.model_validate(row).model_dump(mode="json", exclude_none=True)
                if schema_version == 3:
                    validate_machine_evidence_fact(evidence, family, normalized)
            except ValidationError as exc:
                refusals.append(_fact_refusal(family, row, _validation_reason(exc)))
                checked.append(None)
                continue
            except (TypeError, ValueError) as exc:
                refusals.append(_fact_refusal(family, row, str(exc)))
                checked.append(None)
                continue
            new_index[(family, index)] = len(kept_raw)
            kept_raw.append(row)
            checked.append(normalized)
        admitted[family] = kept_raw
        checked_families[family] = checked

    identities = evidence.get("identities")
    if schema_version in {2, 3} and isinstance(identities, list):
        kept_identities: list = []
        seen: set[tuple[str, int]] = set()
        for identity in identities:
            family = identity.get("fact_family") if isinstance(identity, dict) else None
            fact_index = identity.get("fact_index") if isinstance(identity, dict) else None
            target = None
            if isinstance(family, str) and isinstance(checked_families.get(family), list) and type(fact_index) is int:
                rows = checked_families[family]
                if 0 <= fact_index < len(rows):
                    target = rows[fact_index]
                    if target is None:
                        # Its fact was already refused and reported; the identity
                        # goes with it without a second refusal.
                        continue
            try:
                normalized_identity = EvidenceIdentityIn.model_validate(identity).model_dump(mode="json", exclude_none=True)
                checked_identity = validate_machine_evidence_identity(normalized_identity, checked_families)
                # catalogd's reducer bounds, checked here so an oversized fact
                # costs itself instead of failing the whole reduced batch.
                if len(canonical_value_json(checked_identity.value).encode()) > REDUCER_MAX_VALUE_JSON_BYTES:
                    raise ValueError("fact value exceeds reducer bound")
                raw_locator = checked_identity.value.get("raw_locator")
                if isinstance(raw_locator, str) and len(raw_locator.encode()) > REDUCER_MAX_RAW_LOCATOR_BYTES:
                    raise ValueError("fact raw_locator exceeds reducer bound")
                key = (checked_identity.family, checked_identity.fact_index)
                if key in seen:
                    raise ValueError("machine evidence identity is duplicated")
            except ValidationError as exc:
                refusals.append(_fact_refusal(str(family or "identity"), target, _validation_reason(exc)))
                continue
            except (TypeError, ValueError) as exc:
                refusals.append(_fact_refusal(str(family or "identity"), target, str(exc)))
                continue
            seen.add(key)
            kept_identities.append({**identity, "fact_index": new_index[key]})
        admitted["identities"] = kept_identities
    return admitted, refusals


def _refusal_header(refusals: list[_EvidenceRefusal]) -> str:
    """Group refusals by (family, provider, source, reason); compact and bounded."""

    groups: dict[tuple[str, str | None, str | None, str], int] = {}
    for refusal in refusals:
        key = (refusal.family, refusal.provider, refusal.source, refusal.reason)
        groups[key] = groups.get(key, 0) + 1
    ordered = sorted(groups.items(), key=lambda item: -item[1])
    body = {
        "refused": len(refusals),
        "groups": [
            {"family": family, "provider": provider, "source": source, "reason": reason, "count": count}
            for (family, provider, source, reason), count in ordered[:_MAX_REFUSAL_GROUPS]
        ],
    }
    # Header values must be latin-1; ensure_ascii escapes anything else.
    return json.dumps(body, separators=(",", ":"), ensure_ascii=True)


def _accepted_machine_evidence(
    evidence: object,
    *,
    device_id: str,
) -> _EvidenceAdmission:
    """Return the pre-catalog disposition, the evidence to ship, and refusals.

    ``disposition is None`` means what remains passed route validation and
    catalogd is authoritative for its final disposition (the route reports
    ``partial`` when it also refused some facts). A non-``None`` disposition is
    a refusal before the RPC; the heartbeat still proceeds.
    """

    if evidence is None:
        return _EvidenceAdmission(None, None)
    if not isinstance(evidence, dict):
        agents_machine_evidence_dropped_total.labels(reason="not_an_object").inc()
        logger.warning("Dropping machine evidence device=%s reason=not_an_object", device_id)
        return _EvidenceAdmission("rejected", None)
    try:
        # The envelope is all-or-nothing: without a valid version, bounds and
        # process scopes no fact in it can be trusted.
        MachineEvidenceIn.model_validate({**evidence, **{family: [] for family in _EVIDENCE_FAMILIES}, "identities": []})
        for family in _EVIDENCE_FAMILIES:
            rows = evidence.get(family)
            if rows is not None and (not isinstance(rows, list) or len(rows) > MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY):
                raise ValueError(f"{family} must be a list of at most {MAX_MACHINE_EVIDENCE_FACTS_PER_FAMILY} facts")
        identities = evidence.get("identities")
        if identities is not None and (not isinstance(identities, list) or len(identities) > MAX_REDUCER_EVIDENCE_FACTS):
            raise ValueError(f"identities must be a list of at most {MAX_REDUCER_EVIDENCE_FACTS} rows")
        admitted, refusals = _admit_machine_evidence_facts(evidence)
        parsed = MachineEvidenceIn.model_validate(admitted)
    except ValidationError as exc:
        agents_machine_evidence_dropped_total.labels(reason="invalid").inc()
        reason = _validation_reason(exc)
        logger.warning("Dropping invalid machine evidence device=%s reason=%s", device_id, reason)
        return _EvidenceAdmission("rejected", None, [_EvidenceRefusal("envelope", None, None, _bounded_reason(reason))])
    except (TypeError, ValueError) as exc:
        agents_machine_evidence_dropped_total.labels(reason="invalid").inc()
        logger.warning("Dropping invalid machine evidence device=%s reason=%s", device_id, exc)
        return _EvidenceAdmission("rejected", None, [_EvidenceRefusal("envelope", None, None, _bounded_reason(str(exc)))])
    for _refusal in refusals:
        agents_machine_evidence_dropped_total.labels(reason="invalid_fact").inc()
    if refusals:
        # One line per heartbeat, naming the largest group, so the log stays
        # readable while a machine keeps sending the same bad fact.
        logger.warning(
            "Refused machine evidence facts device=%s refused=%d summary=%s",
            device_id,
            len(refusals),
            _refusal_header(refusals),
        )
        if _machine_evidence_row_count(admitted) == 0:
            return _EvidenceAdmission("rejected", None, refusals)
    # The budget is defined on the normalized serialization (what catalogd
    # receives), so measure exactly that.
    serialized = parsed.model_dump(mode="json", exclude_none=True)
    serialized_size = machine_evidence_bytes(serialized)
    if serialized_size > MAX_MACHINE_EVIDENCE_BYTES:
        disposition, _ = _drop_oversized_machine_evidence(device_id=device_id, size=serialized_size)
        return _EvidenceAdmission(disposition, None, refusals)
    return _EvidenceAdmission(None, serialized, refusals)


def _catalog_machine_evidence_disposition(result: object) -> str:
    """Extract catalogd's canonical evidence disposition from an apply result."""

    if isinstance(result, dict):
        reducer = result.get("shadow_reducer")
        if isinstance(reducer, dict):
            status_value = reducer.get("status")
            if isinstance(status_value, str) and status_value in _MACHINE_EVIDENCE_DISPOSITIONS:
                return status_value
    # A successful old catalog does not provide an evidence receipt. Do not
    # manufacture success: the engine must retain ``unknown``.
    return "unknown"


def _validation_reason(exc: ValidationError) -> str:
    """One bounded line for a rejected evidence payload."""

    errors = exc.errors()
    if not errors:
        return "invalid"
    first = errors[0]
    location = ".".join(str(part) for part in first.get("loc") or ())
    message = str(first.get("msg") or "invalid").splitlines()[0][:200]
    return f"{location}: {message}" if location else message


# How old a certified enumeration may be before the Runtime Host stops treating
# it as authority about absence. The engine's heartbeat cadence is 60s, so 90s is
# a heartbeat and a half: ordinary scheduling jitter stays valid, while a claim
# carried along by a replay or a stalled scan does not.
MACHINE_SCOPE_MAX_AGE = timedelta(seconds=90)
# Clock skew tolerated between the scanning machine and the host. A capture time
# ahead of receipt by more than this is not a capture time.
MACHINE_SCOPE_CLOCK_SKEW = timedelta(seconds=10)


def _machine_process_snapshot_complete(
    machine_evidence: dict | None,
    scope_name: str,
    *,
    received_at: datetime | None = None,
) -> bool:
    """Whether this heartbeat's evidence vouches for a complete process scope.

    A scope is a claim about a moment: `captured_at` is the scan that produced
    it, and absence authority only holds while that observation is current.
    Without the age check, a replayed or stalled projection certifies a snapshot
    of a machine state that no longer exists, and the host acts on absence it
    cannot see. The boot identity must also be single-valued across the
    envelope: two scopes from different boots describe no single machine state.
    """

    if not isinstance(machine_evidence, dict):
        return False
    scopes = machine_evidence.get("process_snapshot_scopes")
    if not isinstance(scopes, list):
        return False
    boots = {
        str(scope.get("machine_boot_id")) for scope in scopes if isinstance(scope, dict) and str(scope.get("machine_boot_id") or "").strip()
    }
    if len(boots) > 1:
        return False
    for scope in scopes:
        if not isinstance(scope, dict) or scope.get("scope") != scope_name or not scope.get("complete"):
            continue
        if not str(scope.get("machine_boot_id") or "").strip():
            continue
        captured_raw = str(scope.get("captured_at") or "").strip()
        if not captured_raw:
            continue
        try:
            captured_at = datetime.fromisoformat(captured_raw.replace("Z", "+00:00"))
        except ValueError:
            continue
        if captured_at.tzinfo is None:
            captured_at = captured_at.replace(tzinfo=timezone.utc)
        if received_at is not None:
            if captured_at > received_at + MACHINE_SCOPE_CLOCK_SKEW:
                continue
            if received_at - captured_at > MACHINE_SCOPE_MAX_AGE:
                continue
        return True
    return False


def _managed_lease_provider_label(lease: ManagedSessionLeaseIn) -> str:
    provider = (lease.provider or "").strip().lower()
    return provider if provider in MANAGED_SESSION_LEASE_PROVIDERS else "other"


def _normalize_unmanaged_provider_session_id(provider: str, provider_session_id: str) -> str:
    """Normalize machine-scanner transcript identifiers to runtime session ids.

    Codex rollout filenames include the timestamp prefix
    ``rollout-YYYY-MM-DDTHH-MM-SS-`` while ingested sessions store only the
    provider UUID suffix. New engines normalize before sending; the Runtime
    Host repeats the normalization so older engines still link.
    """
    value = (provider_session_id or "").strip()
    if provider == "codex":
        match = CODEX_ROLLOUT_ID_RE.match(value)
        if match:
            return match.group(1)
    return value


def _resolved_join_key_value(evidence: ResolvedEvidenceIn, prefix: str) -> str | None:
    match_prefix = f"{prefix}="
    for raw_key in evidence.join_keys:
        key = str(raw_key or "").strip()
        if key.startswith(match_prefix):
            return key[len(match_prefix) :] or None
    return None


def _resolved_session_control_path(session: ResolvedLocalSessionIn) -> str:
    return str(session.control_path or "").strip().lower()


def _managed_leases_from_resolved_sessions(
    sessions: list[ResolvedLocalSessionIn],
    *,
    device_id: str,
    received_at: datetime,
    legacy_leases: list[ManagedSessionLeaseIn],
) -> list[ManagedSessionLeaseIn]:
    legacy_by_session = {lease.session_id: lease for lease in legacy_leases if lease.session_id is not None}
    sequence = max(int(received_at.timestamp() * 1000), 0)
    leases: list[ManagedSessionLeaseIn] = []
    for session in sessions:
        if _resolved_session_control_path(session) != "managed" or session.session_id is None:
            continue
        legacy = legacy_by_session.get(session.session_id)
        observed_at = session.phase_observed_at or session.last_activity_at or session.bridge.heartbeat_at or received_at
        leases.append(
            ManagedSessionLeaseIn(
                session_id=session.session_id,
                provider=session.provider,
                machine_id=(legacy.machine_id if legacy else None) or device_id,
                sequence=(legacy.sequence if legacy else sequence),
                state=session.state,
                bridge_status=session.bridge.status,
                thread_subscription_status=session.bridge.thread_subscription_status,
                observed_at=observed_at,
                lease_ttl_ms=(legacy.lease_ttl_ms if legacy else DEFAULT_MANAGED_SESSION_LEASE_TTL_MS),
            )
        )
    return leases


def _unmanaged_bindings_from_resolved_sessions(
    sessions: list[ResolvedLocalSessionIn],
    *,
    device_id: str,
    received_at: datetime,
) -> list[UnmanagedSessionBindingIn]:
    bindings: list[UnmanagedSessionBindingIn] = []
    for session in sessions:
        control_path = _resolved_session_control_path(session)
        if control_path != "unmanaged":
            continue
        provider_session_id = str(session.provider_session_id or "").strip()
        if not provider_session_id:
            continue
        observed_at = session.last_activity_at or session.phase_observed_at or session.evidence.hook_seen_at or received_at
        bindings.append(
            UnmanagedSessionBindingIn(
                machine_id=device_id,
                provider=session.provider,
                provider_session_id=provider_session_id,
                source_path=_resolved_join_key_value(session.evidence, "source_path"),
                pid=session.process.pid,
                process_start_time=_resolved_process_start_timestamp(session.process),
                cwd=session.workspace.cwd,
                observed_at=observed_at,
            )
        )
    return bindings


def _resolved_process_start_timestamp(process: ResolvedProcessIn) -> datetime | None:
    """Use an RFC3339 identity as legacy binding metadata when available.

    Managed process identities are deliberately opaque at the heartbeat
    boundary. The unmanaged binding table predates that contract and stores a
    datetime, so only parse values that are already RFC3339; platform-native
    `ps` strings remain safely absent there rather than rejecting the entire
    heartbeat.
    """
    raw = str(process.process_start_time or "").strip()
    if raw:
        try:
            return normalize_utc(datetime.fromisoformat(raw.replace("Z", "+00:00")))
        except ValueError:
            pass
    return process.started_at


def _is_managed_session(db: Session, session: AgentSession | None) -> bool:
    if session is None:
        return False
    capabilities = project_session_capabilities(db, session_id=session.id)
    return bool(capabilities.live_control_available or capabilities.host_reattach_available or capabilities.managed_transport is not None)


def _runtime_events_for_missing_unbound_unmanaged_sessions(
    db: Session,
    bindings: list[UnmanagedSessionBindingIn],
    *,
    device_id: str,
    received_at: datetime,
) -> list[RuntimeEventIngest]:
    """Close stale local sessions absent from a complete process snapshot.

    Most unmanaged lifecycle truth flows through ``unmanaged_session_bindings``:
    once a binding has ever been observed, omission from a later complete
    snapshot marks that binding stale. Very short aborted sessions can produce
    transcript/phase events without ever being caught by the fd scan. When the
    engine explicitly sends a complete snapshot for providers whose local
    process identity is covered by the engine, close absent stale sessions
    instead of leaving them "unknown" forever.
    """
    observed_keys: set[tuple[str, str]] = set()
    for binding in bindings:
        provider = (binding.provider or "").strip().lower()
        session_key = _normalize_unmanaged_provider_session_id(
            provider,
            (binding.provider_session_id or "").strip(),
        )
        if provider in MISSING_UNBOUND_UNMANAGED_PROVIDERS and session_key:
            observed_keys.add((provider, session_key))

    # The legacy UnmanagedSessionBinding table is gone; treat every
    # canonical runtime row as eligible (kernel ``SessionConnection`` ingest
    # will replace this path soon). Read all runtime facts in one bounded batch.
    existing_binding_keys: set[tuple[str, str]] = set()
    sessions = db.query(AgentSession).filter(AgentSession.provider.in_(MISSING_UNBOUND_UNMANAGED_PROVIDERS)).all()
    runtime_states = load_runtime_state_map(db, [session.id for session in sessions])

    events: list[RuntimeEventIngest] = []
    for session in sessions:
        state = runtime_states.get(str(session.id))
        if state is None:
            continue
        if str(getattr(state, "device_id", "") or "").strip() != device_id:
            continue
        if getattr(state, "terminal_state", None) is not None:
            continue
        if _is_managed_session(db, session):
            continue
        provider = str(session.provider or state.provider or "").strip().lower()
        provider_session_id = project_provider_session_id(db, session)
        if not str(provider_session_id or "").strip():
            continue
        session_key = _normalize_unmanaged_provider_session_id(
            provider,
            str(provider_session_id or "").strip(),
        )
        if not provider or not session_key:
            continue
        key = (provider, session_key)
        if key in observed_keys or key in existing_binding_keys:
            continue

        freshness_expires_at = normalize_utc(state.freshness_expires_at)
        if freshness_expires_at is not None and freshness_expires_at > received_at:
            continue

        latest_signal_at = max(
            (
                ts
                for ts in (
                    normalize_utc(session.last_activity_at),
                    normalize_utc(state.last_progress_at),
                    normalize_utc(state.last_runtime_signal_at),
                )
                if ts is not None
            ),
            default=None,
        )
        if latest_signal_at is not None and received_at - latest_signal_at < UNBOUND_UNMANAGED_CLOSE_GRACE:
            continue

        timeline_anchor_at = (
            normalize_utc(state.timeline_anchor_at)
            or latest_signal_at
            or normalize_utc(session.last_activity_at)
            or normalize_utc(session.started_at)
            or received_at
        )
        session_id = session.id
        events.append(
            RuntimeEventIngest(
                runtime_key=state.runtime_key,
                session_id=session_id,
                run_id=getattr(state, "run_id", None),
                provider=provider,
                device_id=device_id,
                source=UNMANAGED_PROCESS_SNAPSHOT_SOURCE,
                kind="terminal_signal",
                occurred_at=received_at,
                dedupe_key=(
                    f"engine-unmanaged-unbound-missing-terminal:{device_id}:{session_id}:"
                    f"{getattr(state, 'run_id', None) or ''}:{int(state.runtime_version or 0)}:"
                    f"{timeline_anchor_at.isoformat()}"
                ),
                payload={
                    "terminal_state": "process_gone",
                    "terminal_reason": "process_gone",
                    "terminal_source": UNMANAGED_PROCESS_SNAPSHOT_SOURCE,
                    "timeline_anchor_at": timeline_anchor_at.isoformat(),
                },
            )
        )

    return events


def _publish_state_changes(result: dict, *, commit_seq: str, exact_replay: bool) -> None:
    """Wake the viewers of every session whose served state this heartbeat changed.

    A session's state label is computed from its fact heads, and for a hook
    provider (a phase event that names no run) those heads arrive only here, in
    the machine evidence. The runtime event that preceded them already woke the
    page, which refetched and read the old head; without a wake at this commit
    it kept that label until something unrelated refreshed it. Measured
    2026-11-12 on Antigravity Helm: "Thinking" through a whole tool run in 7 of
    13 browser runs, and after the turn had ended.
    """
    if exact_replay:
        return
    reducer = result.get("shadow_reducer")
    session_ids = reducer.get("changed_session_ids") if isinstance(reducer, dict) else None
    if not isinstance(session_ids, list) or not session_ids:
        return
    from zerg.services.session_pubsub import publish_session_runtime_update

    for session_id in session_ids:
        if isinstance(session_id, str) and session_id:
            publish_session_runtime_update(
                session_id=session_id,
                provider=None,
                source="machine_evidence",
                catalog_commit_seq=commit_seq,
            )


@router.post(
    "/heartbeat",
    status_code=status.HTTP_204_NO_CONTENT,
    response_class=Response,
    openapi_extra={
        "requestBody": {
            "required": True,
            "content": {"application/json": {"schema": _heartbeat_openapi_request_schema()}},
        },
        "parameters": [
            {
                "name": "Content-Encoding",
                "in": "header",
                "required": False,
                "description": "Send gzip when compressing the heartbeat request body.",
                "schema": {"type": "string", "enum": ["identity", "gzip"]},
            }
        ],
    },
)
async def ingest_heartbeat(
    request: Request,
    db: Session | None = Depends(_heartbeat_db_dependency),
    _token: DeviceToken | None = Depends(verify_agents_caller),
) -> Response:
    """Accept a heartbeat from an engine daemon.

    Upserts (inserts) a new heartbeat row per device. History is retained
    for 30 days; older rows are cleaned up by the stale agent detection job.
    """
    _token = caller_principal(_token)
    auth_kind_label = "device_token" if _token is not None else "none"
    request_status_label = "internal_error"

    try:
        timing = request.state.heartbeat_timing
        body_started = time.monotonic()
        raw_body = await request.body()
        timing["body_read_ms"] = (time.monotonic() - body_started) * 1000
        timing["wire_bytes"] = len(raw_body)
        agents_heartbeat_payload_bytes.observe(len(raw_body))

        decode_started = time.monotonic()
        try:
            decoded_body = _decode_heartbeat_body(raw_body, request.headers.get("Content-Encoding", "identity"))
        finally:
            timing["gzip_decode_ms"] = (time.monotonic() - decode_started) * 1000
        timing["decoded_bytes"] = len(decoded_body)

        parse_started = time.monotonic()
        try:
            try:
                decoded_payload = json.loads(decoded_body)
            except (json.JSONDecodeError, UnicodeDecodeError) as exc:
                error_position = exc.pos if isinstance(exc, json.JSONDecodeError) else exc.start
                raise RequestValidationError(
                    [
                        {
                            "type": "json_invalid",
                            "loc": ("body", error_position),
                            "msg": "JSON decode error",
                            "input": {},
                            "ctx": {"error": str(exc)},
                        }
                    ],
                    body=decoded_body,
                ) from exc
            try:
                payload = HeartbeatIn.model_validate(decoded_payload)
            except ValidationError as exc:
                raise RequestValidationError(exc.errors(), body=decoded_payload) from exc
        finally:
            timing["json_parse_validation_ms"] = (time.monotonic() - parse_started) * 1000

        # Device-token identity is authoritative. In AUTH_DISABLED/dev mode,
        # preserve the explicit machine identity used by storage and control
        # WebSocket requests; only fall back to the peer address when absent.
        explicit_machine_id = request.headers.get("X-Longhouse-Machine-Id")
        fallback_machine_id = request.client.host if request.client else "unknown"
        try:
            device_id = resolve_machine_id(
                _token,
                explicit_machine_id=explicit_machine_id,
                fallback_machine_id=fallback_machine_id,
            )
        except ValueError as exc:
            raise HTTPException(status_code=status.HTTP_400_BAD_REQUEST, detail=str(exc)) from exc

        evidence_started = time.monotonic()
        timing["evidence_rows"] = _machine_evidence_row_count(payload.machine_evidence)
        evidence_admission = _accepted_machine_evidence(
            payload.machine_evidence,
            device_id=device_id,
        )
        pre_catalog_evidence_disposition = evidence_admission.disposition
        machine_evidence = evidence_admission.evidence
        timing["evidence_validation_ms"] = (time.monotonic() - evidence_started) * 1000

        retention_started = time.monotonic()
        # Retain only the stamp fields directly. The large evidence document and
        # per-session arrays travel separately or are deliberately not retained.
        payload_for_retention = payload.model_dump(mode="json", include=_HEARTBEAT_RETENTION_FIELDS)
        if "history_import" not in payload.model_fields_set:
            payload_for_retention.pop("history_import", None)
        if "shipping_progress" not in payload.model_fields_set:
            payload_for_retention.pop("shipping_progress", None)
        for field_name in (
            "storage_v2_outbox",
            "managed_launch_recovery",
            "runtime_event_outbox",
        ):
            if field_name not in payload.model_fields_set:
                payload_for_retention.pop(field_name, None)
        payload_json = json.dumps(_retained_heartbeat_evidence(payload_for_retention))
        timing["retention_copy_build_ms"] = (time.monotonic() - retention_started) * 1000
        last_ship_at: datetime | None = None
        if payload.last_ship_at:
            try:
                last_ship_at = datetime.fromisoformat(payload.last_ship_at.replace("Z", "+00:00"))
            except ValueError:
                pass
        last_ship_attempt_at: datetime | None = None
        if payload.last_ship_attempt_at:
            try:
                last_ship_attempt_at = datetime.fromisoformat(payload.last_ship_attempt_at.replace("Z", "+00:00"))
            except ValueError:
                pass

        _device_id = device_id
        _payload_json = payload_json
        _now = datetime.now(timezone.utc)
        _version = payload.version
        _last_ship = last_ship_at
        _last_ship_attempt = last_ship_attempt_at
        _last_ship_result = payload.last_ship_result
        _last_ship_latency_ms = payload.last_ship_latency_ms
        _last_ship_http_status = payload.last_ship_http_status
        _spool = payload.spool_pending_count
        _spool_dead = payload.spool_dead_count
        _parse_err = payload.parse_error_count_1h
        _ship_attempts = payload.ship_attempts_1h
        _ship_successes = payload.ship_successes_1h
        _ship_rate_limited = payload.ship_rate_limited_1h
        _ship_server_errors = payload.ship_server_errors_1h
        _ship_payload_rejections = payload.ship_payload_rejections_1h
        _ship_payload_too_large = payload.ship_payload_too_large_1h
        _ship_retryable_client_errors = payload.ship_retryable_client_errors_1h
        _ship_connect_errors = payload.ship_connect_errors_1h
        _ship_latency_p50 = payload.ship_latency_p50_ms_1h
        _ship_latency_p95 = payload.ship_latency_p95_ms_1h
        _disk = payload.disk_free_bytes
        _offline = 1 if payload.is_offline else 0
        _resolved_sessions = payload.sessions
        _resolved_sessions_present = "sessions" in payload.model_fields_set
        _managed_leases = (
            _managed_leases_from_resolved_sessions(
                _resolved_sessions,
                device_id=_device_id,
                received_at=_now,
                legacy_leases=payload.managed_sessions,
            )
            if _resolved_sessions_present
            else payload.managed_sessions
        )
        # A partial scan can refresh observed owners, but omission is not
        # evidence that an unobserved owner has lost control.
        _managed_leases_present = (
            _resolved_sessions_present or "managed_sessions" in payload.model_fields_set
        ) and _machine_process_snapshot_complete(machine_evidence, "managed_state_files", received_at=_now)
        _unmanaged_bindings = (
            _unmanaged_bindings_from_resolved_sessions(
                _resolved_sessions,
                device_id=_device_id,
                received_at=_now,
            )
            if _resolved_sessions_present
            else payload.unmanaged_session_bindings
        )
        # Omission is authoritative only when the Machine Agent explicitly
        # says it enumerated the complete process scope. Legacy field
        # presence and partial/incremental scans fail open.
        _unmanaged_bindings_present = _machine_process_snapshot_complete(machine_evidence, "unmanaged_provider_processes", received_at=_now)

        incoming_sessions_digest = str(payload.sessions_digest or "").strip() or None

        heartbeat_stamp_kwargs = {
            "device_id": _device_id,
            "received_at": _now,
            "version": _version,
            "last_ship_at": _last_ship,
            "last_ship_attempt_at": _last_ship_attempt,
            "last_ship_result": _last_ship_result,
            "last_ship_latency_ms": _last_ship_latency_ms,
            "last_ship_http_status": _last_ship_http_status,
            "spool_pending": _spool,
            "spool_dead": _spool_dead,
            "parse_errors_1h": _parse_err,
            "ship_attempts_1h": _ship_attempts,
            "ship_successes_1h": _ship_successes,
            "ship_rate_limited_1h": _ship_rate_limited,
            "ship_server_errors_1h": _ship_server_errors,
            "ship_payload_rejections_1h": _ship_payload_rejections,
            "ship_payload_too_large_1h": _ship_payload_too_large,
            "ship_retryable_client_errors_1h": _ship_retryable_client_errors,
            "ship_connect_errors_1h": _ship_connect_errors,
            "ship_latency_p50_ms_1h": _ship_latency_p50,
            "ship_latency_p95_ms_1h": _ship_latency_p95,
            "disk_free_bytes": _disk,
            "is_offline": _offline,
            "raw_json": _payload_json,
            "sessions_digest": incoming_sessions_digest,
            "sessions_sequence": payload.sessions_sequence,
        }

        request_age = time.monotonic() - request.state.heartbeat_timing_started_at
        skip_reason = "request_aged" if request_age > _HEARTBEAT_DISPATCH_MAX_AGE_SECONDS else None
        if skip_reason is None and await request.is_disconnected():
            skip_reason = "client_disconnected"
        if skip_reason is not None:
            timing["write_skipped"] = skip_reason
            request_status_label = "abandoned"
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={"code": "heartbeat_abandoned", "retryable": True},
                headers={"Retry-After": "1"},
            )

        write_started = time.monotonic()
        try:
            catalogd = get_catalogd_client()
            if catalogd is None:
                raise HTTPException(
                    status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                    detail={
                        "code": "catalog_unavailable",
                        "message": "Catalog mutation is temporarily unavailable.",
                    },
                    headers=catalog_backpressure_headers(),
                )
            rpc_started = time.monotonic()
            try:
                result = await catalogd.call(
                    "machine.heartbeat.apply.v2",
                    {
                        "heartbeat": {
                            key: (value.isoformat() if isinstance(value, datetime) else value)
                            for key, value in heartbeat_stamp_kwargs.items()
                        },
                        "machine_evidence": machine_evidence,
                        "managed_leases": [lease.model_dump(mode="json") for lease in _managed_leases],
                        "managed_leases_present": _managed_leases_present,
                        "owner_id": getattr(_token, "owner_id", None),
                    },
                    timeout_seconds=_HOT_HEARTBEAT_QUEUE_TIMEOUT_SECONDS,
                )
            finally:
                timing["catalogd_rpc_ms"] = (time.monotonic() - rpc_started) * 1000
            previous_sessions_digest = result.get("previous_sessions_digest")
            commit_seq = result.get("commit_seq")
            exact_replay = result.get("exact_replay")
            catalog_evidence_disposition = _catalog_machine_evidence_disposition(result)
            evidence_disposition = pre_catalog_evidence_disposition or catalog_evidence_disposition
            if (
                (previous_sessions_digest is not None and not isinstance(previous_sessions_digest, str))
                or not isinstance(commit_seq, str)
                or not commit_seq.isdecimal()
                or type(exact_replay) is not bool
            ):
                raise HTTPException(
                    status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                    detail={
                        "code": "catalog_protocol_error",
                        "message": "Catalog returned an invalid heartbeat result.",
                    },
                )
        except WriteQueueTimeoutError:
            request_status_label = "write_backpressure"
            raise
        except CatalogUnavailable as exc:
            request_status_label = "write_backpressure"
            raise HTTPException(
                status_code=status.HTTP_503_SERVICE_UNAVAILABLE,
                detail={
                    "code": "catalog_unavailable",
                    "message": "Catalog mutation is temporarily unavailable.",
                },
                headers=catalog_backpressure_headers(),
            ) from exc
        except CatalogRemoteError as exc:
            request_status_label = "write_backpressure" if exc.retryable else "internal_error"
            # A refused heartbeat is a machine that stops looking
            # alive, so the reason belongs in the log next to the
            # device it silenced rather than only in the response --
            # and in a counter, because the 2026-09-17 outage was a
            # refused heartbeat that nothing surfaced.
            agents_heartbeat_rejected_total.labels(
                code=str(exc.code),
                retryable=str(bool(exc.retryable)).lower(),
            ).inc()
            logger.warning(
                "Heartbeat rejected device=%s code=%s retryable=%s reason=%s",
                _device_id,
                exc.code,
                exc.retryable,
                exc,
            )
            raise HTTPException(
                status_code=(status.HTTP_503_SERVICE_UNAVAILABLE if exc.retryable else status.HTTP_500_INTERNAL_SERVER_ERROR),
                detail={
                    "code": "catalog_unavailable" if exc.retryable else "catalog_operation_failed",
                    "message": ("Catalog mutation is temporarily unavailable." if exc.retryable else "Catalog heartbeat mutation failed."),
                },
                headers=catalog_backpressure_headers() if exc.retryable else None,
            ) from exc
        _publish_state_changes(result, commit_seq=commit_seq, exact_replay=exact_replay)
        write_ms = round((time.monotonic() - write_started) * 1000, 1)
        agents_heartbeat_write_seconds.observe(write_ms / 1000.0)

        request_status_label = "ok"
        response_headers = {_MACHINE_EVIDENCE_ACK_HEADER: evidence_disposition}
        if evidence_admission.refusals:
            if evidence_disposition == "applied":
                # Catalogd applied what survived; the machine must still learn
                # that some of what it sent was not.
                response_headers[_MACHINE_EVIDENCE_ACK_HEADER] = "partial"
            response_headers[_MACHINE_EVIDENCE_REFUSED_HEADER] = _refusal_header(evidence_admission.refusals)
        return Response(
            status_code=status.HTTP_204_NO_CONTENT,
            headers=response_headers,
        )
    except RequestValidationError:
        request_status_label = "http_error"
        raise
    except HTTPException:
        # Preserve typed route errors such as hot-write backpressure instead
        # of logging them as heartbeat ingest internals.
        if request_status_label == "internal_error":
            request_status_label = "http_error"
        raise
    except Exception:
        request_status_label = "internal_error"
        raise
    finally:
        agents_heartbeat_requests_total.labels(
            auth_kind=auth_kind_label,
            status=request_status_label,
        ).inc()
