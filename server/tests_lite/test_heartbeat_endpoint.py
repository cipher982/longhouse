"""Tests for the agent heartbeat ingest endpoint.

``POST /agents/heartbeat`` is one catalogd RPC. The route validates the wire
payload, derives managed control leases from the engine's resolved sessions,
and hands ``machine.heartbeat.apply.v2`` a heartbeat stamp; it never opens the
archive database. So every effect these tests observe, they observe in the live
catalog the fixtures provision -- ``live_heartbeat_stamps`` for retention and
telemetry, ``live_control_leases`` for managed control.

What happens *behind* that RPC -- replay identity, retention semantics,
snapshot reconciliation, the shadow reducers -- belongs to catalogd and is
covered in ``test_catalogd_heartbeat``. What these tests own is the route: what
it rejects, what it retains, and what it hands the catalog.
"""
# ruff: noqa: F811

from __future__ import annotations

import gzip
import hashlib
import json
import os
import time
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from typing import Any
from uuid import uuid4

import pytest
from cryptography.fernet import Fernet
from fastapi import Request

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

from tests_lite.live_catalog_harness import live_catalog  # noqa: E402, F401, F811
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: E402, F401, F811
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.dependencies.agents_auth import verify_agents_caller  # noqa: E402
from zerg.machine_evidence import canonical_evidence_hash  # noqa: E402
from zerg.machine_evidence import validate_machine_evidence_identities  # noqa: E402
from zerg.models.live_store import LiveControlLease  # noqa: E402
from zerg.models.live_store import LiveHeartbeatStamp  # noqa: E402
from zerg.models.live_store import LiveSession  # noqa: E402
from zerg.models.live_store import LiveSessionCatalog  # noqa: E402
from zerg.models.live_store import LiveSessionConnection  # noqa: E402
from zerg.models.live_store import LiveSessionRun  # noqa: E402
from zerg.models.live_store import LiveSessionThread  # noqa: E402
from zerg.services.agent_heartbeat_health import DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS  # noqa: E402
from zerg.services.catalogd_supervisor import catalogd_paths  # noqa: E402
from zerg.services.session_runtime import runtime_key_for_session  # noqa: E402

OWNER_EMAIL = "owner@heartbeat.test"
DEVICE_ID = "cinder"

# ---------------------------------------------------------------------------
# Enrollment and catalog reads
# ---------------------------------------------------------------------------


def _enroll(live_catalog, *device_ids: str) -> dict[str, dict[str, str]]:
    """One owner, one device token per device: the heartbeat's real identity."""

    owner_id = live_catalog.create_user(OWNER_EMAIL)
    return {
        device_id: {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id=device_id)} for device_id in device_ids
    }


def _headers(live_catalog, device_id: str = DEVICE_ID) -> dict[str, str]:
    return _enroll(live_catalog, device_id)[device_id]


def _catalog_rows(table) -> list[dict[str, Any]]:
    """Rows the daemon committed, read from the live catalog database itself."""

    engine = create_catalog_engine(catalogd_paths()[0])
    try:
        with engine.connect() as connection:
            return [dict(row) for row in connection.execute(table.select()).mappings()]
    finally:
        engine.dispose()


def _stamps(device_id: str | None = None) -> list[dict[str, Any]]:
    rows = _catalog_rows(LiveHeartbeatStamp.__table__)
    if device_id is not None:
        rows = [row for row in rows if row["device_id"] == device_id]
    return sorted(rows, key=lambda row: row["id"])


def _one_stamp(device_id: str | None = None) -> dict[str, Any]:
    rows = _stamps(device_id)
    assert len(rows) == 1, f"expected exactly one heartbeat stamp, got {len(rows)}"
    return rows[0]


def _leases() -> list[dict[str, Any]]:
    return sorted(_catalog_rows(LiveControlLease.__table__), key=lambda row: row["id"])


def _lease_payload(row: dict[str, Any]) -> dict[str, Any]:
    return json.loads(row["payload_json"] or "{}")


def _naive(value: datetime | None) -> datetime | None:
    if value is None or value.tzinfo is None:
        return value
    return value.astimezone(UTC).replace(tzinfo=None)


_STAMP_FIELD_DEFAULTS: dict[str, Any] = {
    "version": "seeded",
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
    "sessions_digest": None,
    "sessions_sequence": None,
}


def _seed_stamp(live_catalog, *, device_id: str, received_at: datetime, **overrides: Any) -> None:
    """Apply one heartbeat straight through the RPC the route calls."""

    live_catalog.rpc(
        "machine.heartbeat.apply.v2",
        {
            "heartbeat": {
                "device_id": device_id,
                "received_at": received_at.isoformat(),
                **_STAMP_FIELD_DEFAULTS,
                **overrides,
            },
            "managed_leases": [],
            "managed_leases_present": False,
            "owner_id": None,
        },
    )


# ---------------------------------------------------------------------------
# Payload builders
# ---------------------------------------------------------------------------


def _managed_snapshot_evidence(*, complete: bool) -> dict[str, Any]:
    captured_at = datetime.now(UTC).isoformat()
    return {
        "schema_version": 1,
        "observed_at": captured_at,
        "process_snapshot_scopes": [
            {
                "scope": "managed_state_files",
                "complete": complete,
                "captured_at": captured_at,
                "source": "managed_provider_scan",
                # A certificate is only about a boot: without the identity the
                # host cannot tie the enumeration to the machine state it saw.
                "machine_boot_id": "macos:test-boot:1",
            }
        ],
    }


def _machine_evidence_payload() -> dict[str, object]:
    observed_at = "2026-05-08T12:00:00Z"
    process = [
        {
            "provider": provider,
            "session_id": f"{provider}-session" if provider != "antigravity" else None,
            "provider_session_id": f"{provider}-provider-session",
            "role": "provider",
            "pid": 100 + index,
            "process_start_time": "Thu May  8 11:59:00 2026",
            "boot_id": "macos:1777970400:0",
            "cwd": f"/tmp/{provider}",
            "alive": True,
            "source": "provider_process_scan",
            "observed_at": observed_at,
        }
        for index, provider in enumerate(("codex", "claude", "opencode", "cursor", "antigravity"))
    ]
    control = [
        {
            "provider": provider,
            "session_id": f"{provider}-session",
            "provider_session_id": f"{provider}-provider-session",
            "ownership": "managed",
            "state": "attached",
            "bridge_status": "ready",
            "lease_ttl_ms": 900_000,
            "source": "provider_control_scan",
            "observed_at": observed_at,
        }
        for provider in ("codex", "claude", "opencode", "cursor")
    ]
    transcript = [
        {
            "provider": provider,
            "session_id": None if provider == "antigravity" else f"{provider}-session",
            "provider_session_id": f"{provider}-provider-session",
            "source_path": f"/tmp/{provider}.jsonl",
            "source_offset": 12,
            "source": "provider_transcript_scan",
            "observed_at": observed_at,
        }
        for provider in ("codex", "claude", "opencode", "antigravity")
    ]
    return {
        "schema_version": 1,
        "observed_at": observed_at,
        "process": process,
        "activity": [
            {
                "provider": "codex",
                "session_id": "codex-session",
                "kind": "running",
                "raw_kind": "running",
                "tool_name": "Shell",
                "source": "codex_bridge",
                "observed_at": observed_at,
                "valid_until": "2026-05-08T12:10:00Z",
            }
        ],
        "control": control,
        "transcript": transcript,
        "process_snapshot_scopes": [
            {
                "scope": "managed_state_files",
                "complete": True,
                "captured_at": observed_at,
                "machine_boot_id": "macos:1777970400:0",
                "source": "managed_provider_scan",
            },
            {
                "scope": "unmanaged_provider_processes",
                "complete": True,
                "captured_at": observed_at,
                "machine_boot_id": "macos:1777970400:0",
                "source": "unmanaged_process_scan",
            },
        ],
        "readiness": [
            {
                "provider": "antigravity",
                "session_id": "antigravity-session",
                "operation": "send_input",
                "hook_installed": True,
                "recent_hook_observed": True,
                "claim_observed": True,
                "response_observed": True,
                "continuation_observed": False,
                "hook_event": "PreInvocation",
                "hook_observed_at": observed_at,
                "claim_message_id": "message-1",
                "claimed_at": observed_at,
                "response_event": "PreInvocation",
                "response_at": observed_at,
                "response_status": "ok",
                "observed_at": observed_at,
                "valid_until": "2026-05-08T12:02:00Z",
                "source": "antigravity_hook_state",
                "raw_locator": "/tmp/antigravity-session.json",
                "reason_codes": [],
            }
        ],
    }


def _process_identity(evidence: dict[str, object]) -> dict[str, object]:
    process = evidence["process"]
    assert isinstance(process, list)
    fact = process[0]
    provider = str(fact["provider"])
    pid = int(fact["pid"])
    process_start = str(fact["process_start_time"])
    generation = hashlib.sha256(f"{provider}:{pid}:{process_start}".encode()).hexdigest()
    boot = hashlib.sha256(str(fact["boot_id"]).encode()).hexdigest()
    return {
        "fact_family": "process",
        "fact_index": 0,
        "subject_key": f"process:{'0' * 64}:{provider}:{boot}:{pid}:{generation}",
        "source": fact["source"],
        "source_epoch": generation,
        "source_seq": None,
        "sequenced": False,
        "dedupe_key": "a" * 64,
        "evidence_hash": canonical_evidence_hash(fact),
    }


def _resolved_managed_session(
    session_id,
    *,
    provider: str = "codex",
    state: str = "attached",
    bridge_status: str = "ready",
    thread_subscription_status: str | None = "subscribed",
    phase: str = "idle",
) -> dict[str, object]:
    bridge: dict[str, object] = {
        "bridge_pid": 4202,
        "app_server_pid": 4203,
        "heartbeat_at": "2026-05-05T11:59:58Z",
        "status": bridge_status,
    }
    if thread_subscription_status is not None:
        bridge["thread_subscription_status"] = thread_subscription_status
    return {
        "session_id": str(session_id),
        "provider": provider,
        "provider_session_id": f"thread-{provider}",
        "control_path": "managed",
        "presentation_state": "managed_attached",
        "state": state,
        "phase": phase,
        "phase_observed_at": "2026-05-05T11:59:58Z",
        "last_activity_at": "2026-05-05T11:59:58Z",
        "workspace": {"cwd": "/Users/test/git/zerg", "label": "zerg"},
        "process": {
            "pid": 4201,
            "process_start_time": "Mon May  5 11:20:00 2026",
            "boot_id": "macos:1777970400:0",
            "started_at": "2026-05-05T11:20:00Z",
        },
        "bridge": bridge,
        "evidence": {"process_observed": True, "transcript_observed": True},
        "reason_codes": [] if state == "attached" else [state],
    }


def _seed_open_run(session_id, *, provider: str = "codex") -> tuple[str, str]:
    """A session whose run is still open, as while the provider is running."""

    started_at = datetime.now(UTC) - timedelta(minutes=5)
    thread_id = str(uuid4())
    run_id = str(uuid4())
    engine = create_catalog_engine(catalogd_paths()[0])
    try:
        with engine.begin() as connection:
            connection.execute(
                LiveSessionCatalog.__table__.insert().values(
                    session_id=str(session_id),
                    provider=provider,
                    environment="development",
                    device_id=DEVICE_ID,
                    started_at=started_at,
                    primary_thread_id=thread_id,
                    created_at=started_at,
                    updated_at=started_at,
                )
            )
            connection.execute(
                LiveSessionThread.__table__.insert().values(
                    id=thread_id,
                    session_id=str(session_id),
                    provider=provider,
                    branch_kind="root",
                    is_primary=1,
                    created_at=started_at,
                    updated_at=started_at,
                )
            )
            connection.execute(
                LiveSessionRun.__table__.insert().values(
                    id=run_id,
                    thread_id=thread_id,
                    provider=provider,
                    host_id=DEVICE_ID,
                    launch_origin="longhouse_spawned",
                    started_at=started_at,
                )
            )
    finally:
        engine.dispose()
    return thread_id, run_id


def _legacy_lease(session_id, *, provider: str, machine_id: str) -> dict[str, object]:
    return {
        "session_id": str(session_id),
        "provider": provider,
        "machine_id": machine_id,
        "sequence": 42,
        "state": "attached",
        "phase": "idle",
        "bridge_status": "ready",
        "observed_at": "2026-05-05T11:59:58Z",
        "lease_ttl_ms": 900_000,
    }


# ---------------------------------------------------------------------------
# Stamp retention and telemetry
# ---------------------------------------------------------------------------


def test_heartbeat_endpoint_creates_row(live_catalog, live_catalog_client):
    """POST /agents/heartbeat commits one heartbeat stamp to the live catalog."""

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.5.0",
            "daemon_pid": 12345,
            "spool_pending_count": 3,
            "parse_error_count_1h": 0,
            "disk_free_bytes": 50_000_000_000,
            "is_offline": False,
        },
    )
    assert response.status_code == 204, response.text
    assert response.headers["x-longhouse-machine-evidence"] == "no_evidence"
    assert response.headers["x-longhouse-request-encodings"] == "gzip"
    assert response.headers["x-longhouse-machine-fresh-horizon"] == str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)

    stamp = _one_stamp()
    assert stamp["device_id"] == DEVICE_ID
    assert stamp["version"] == "0.5.0"
    assert stamp["last_ship_attempt_at"] is None
    assert stamp["last_ship_result"] is None
    assert stamp["last_ship_latency_ms"] is None
    assert stamp["last_ship_http_status"] is None
    assert stamp["spool_pending"] == 3
    assert stamp["spool_dead"] == 0
    assert stamp["ship_attempts_1h"] == 0
    assert stamp["ship_successes_1h"] == 0
    assert stamp["ship_rate_limited_1h"] == 0
    assert stamp["ship_server_errors_1h"] == 0
    assert stamp["ship_payload_rejections_1h"] == 0
    assert stamp["ship_payload_too_large_1h"] == 0
    assert stamp["ship_retryable_client_errors_1h"] == 0
    assert stamp["ship_connect_errors_1h"] == 0
    assert stamp["ship_latency_p50_ms_1h"] is None
    assert stamp["ship_latency_p95_ms_1h"] is None
    assert stamp["disk_free_bytes"] == 50_000_000_000
    assert stamp["is_offline"] == 0


def test_heartbeat_openapi_body_schema_resolves_nested_types():
    from zerg.main import api_app

    paths = api_app.openapi()["paths"]
    path = next(path for path in paths if path.endswith("/agents/heartbeat"))
    schema = paths[path]["post"]["requestBody"]["content"]["application/json"]["schema"]
    nodes = [schema]
    while nodes:
        node = nodes.pop()
        if isinstance(node, dict):
            assert "$ref" not in node
            nodes.extend(node.values())
        elif isinstance(node, list):
            nodes.extend(node)


def test_heartbeat_gzip_round_trip_matches_identity(live_catalog, live_catalog_client):
    device_id = "gzip-round-trip-machine"
    headers = _headers(live_catalog, device_id)
    payload = {
        "version": "gzip-round-trip",
        "daemon_pid": 731,
        "spool_pending_count": 4,
        "disk_free_bytes": 1_234_567,
    }
    identity_response = live_catalog_client.post("/agents/heartbeat", headers=headers, json=payload)
    encoded_body = json.dumps(payload, separators=(",", ":")).encode("utf-8")
    gzip_response = live_catalog_client.post(
        "/agents/heartbeat",
        headers={**headers, "Content-Encoding": "gzip"},
        content=gzip.compress(encoded_body),
    )

    assert identity_response.status_code == 204, identity_response.text
    assert gzip_response.status_code == 204, gzip_response.text
    assert gzip_response.headers["x-longhouse-request-encodings"] == "gzip"
    assert gzip_response.headers["x-longhouse-machine-fresh-horizon"] == str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)
    stamps = _stamps(device_id)
    assert len(stamps) == 2
    assert stamps[0]["raw_json"] == stamps[1]["raw_json"]


def test_heartbeat_rejects_gzip_beyond_decoded_limit(live_catalog, live_catalog_client):
    headers = _headers(live_catalog, "oversized-gzip-machine")
    decoded_body = b'{"version":"' + b"x" * (8 * 1024 * 1024) + b'"}'
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers={**headers, "Content-Encoding": "gzip"},
        content=gzip.compress(decoded_body),
    )

    assert response.status_code == 413
    assert response.headers["x-longhouse-request-encodings"] == "gzip"
    assert response.headers["x-longhouse-machine-fresh-horizon"] == str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)
    assert _stamps("oversized-gzip-machine") == []


def test_heartbeat_identity_body_keeps_legacy_size_behavior(live_catalog, live_catalog_client):
    from zerg.routers.heartbeat import MAX_HEARTBEAT_DECODED_BYTES

    device_id = "large-identity-machine"
    headers = _headers(live_catalog, device_id)
    body = json.dumps({"version": "large-identity"}, separators=(",", ":")).encode("utf-8")
    body += b" " * (MAX_HEARTBEAT_DECODED_BYTES + 1)

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers={**headers, "Content-Type": "application/json"},
        content=body,
    )

    assert response.status_code == 204, response.text
    assert _one_stamp(device_id)["version"] == "large-identity"


def test_heartbeat_rejects_corrupt_gzip(live_catalog, live_catalog_client):
    headers = _headers(live_catalog, "corrupt-gzip-machine")
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers={**headers, "Content-Encoding": "gzip"},
        content=b"not a gzip stream",
    )

    assert response.status_code == 400
    assert response.headers["x-longhouse-request-encodings"] == "gzip"
    assert response.headers["x-longhouse-machine-fresh-horizon"] == str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)
    assert _stamps("corrupt-gzip-machine") == []


def test_heartbeat_parse_once_retains_the_legacy_stamp_bytes(live_catalog, live_catalog_client):
    from zerg.routers.heartbeat import HeartbeatIn
    from zerg.routers.heartbeat import _retained_heartbeat_evidence

    device_id = "parse-once-machine"
    headers = _headers(live_catalog, device_id)
    payload = {
        "version": "retention-fixture",
        "daemon_pid": 91,
        "last_ship_at": "2026-10-06T08:00:00Z",
        "spool_pending_count": 2,
        "shipping_progress": {
            "pending_work": True,
            "stalled": False,
            "seconds_without_progress": 8,
            "observed_at": "2026-10-06T08:00:00Z",
        },
        "storage_v2_outbox": {"pending_count": 3},
        "managed_launch_recovery": {"active_count": 1},
        "runtime_event_outbox": {"pending_count": 5},
        "machine_evidence": _machine_evidence_payload(),
    }
    legacy_model = HeartbeatIn.model_validate(payload)
    legacy_payload = legacy_model.model_dump(mode="json")
    for field_name in (
        "history_import",
        "shipping_progress",
        "storage_v2_outbox",
        "managed_launch_recovery",
        "runtime_event_outbox",
    ):
        if field_name not in legacy_model.model_fields_set:
            legacy_payload.pop(field_name, None)
    legacy_payload.pop("machine_evidence", None)
    expected_raw_json = json.dumps(_retained_heartbeat_evidence(legacy_payload))

    response = live_catalog_client.post("/agents/heartbeat", headers=headers, json=payload)

    assert response.status_code == 204, response.text
    assert _one_stamp(device_id)["raw_json"] == expected_raw_json


def test_heartbeat_aged_request_does_not_dispatch_catalog_write(live_catalog):
    device_id = "aged-heartbeat-machine"
    owner_id = live_catalog.create_user("owner@aged-heartbeat.test")

    def aged_caller(request: Request):
        request.state.heartbeat_timing_started_at = time.monotonic() - 6
        return SimpleNamespace(id="aged-token", owner_id=owner_id, device_id=device_id)

    with live_catalog.http_client(extra_overrides={verify_agents_caller: aged_caller}) as client:
        response = client.post("/agents/heartbeat", json={"version": "aged"})

    assert response.status_code == 503, response.text
    assert response.json()["detail"]["code"] == "heartbeat_abandoned"
    assert response.headers["x-longhouse-request-encodings"] == "gzip"
    assert response.headers["x-longhouse-machine-fresh-horizon"] == str(DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS)
    assert _stamps(device_id) == []


def test_heartbeat_backpressure_names_a_retry_window(live_catalog, monkeypatch):
    """A busy catalog answers with a pacing hint, not a bare 503.

    Without ``Retry-After`` every machine retried on its own cadence into the one
    writer: on 2026-11-13 a 148s writer hold became 3,315 refused ingest batches
    in 75 minutes. The Machine Agent paces each lane by this header already.
    """

    owner_id = live_catalog.create_user("owner@backpressure.test")
    headers = {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id="busy-machine")}
    monkeypatch.setattr("zerg.routers.heartbeat.get_catalogd_client", lambda: None)

    with live_catalog.http_client() as client:
        response = client.post("/agents/heartbeat", headers=headers, json={"version": "backpressure"})

    assert response.status_code == 503, response.text
    assert response.json()["detail"]["code"] == "catalog_unavailable"
    assert response.headers["retry-after"] == "5"


class _ReducerResultClient:
    """The real catalog client, with the reducer outcome a heartbeat's evidence would have had."""

    def __init__(self, real, *, changed_session_ids: list[str], exact_replay: bool = False) -> None:
        self._real = real
        self._changed = changed_session_ids
        self._exact_replay = exact_replay
        self.commit_seq: str | None = None

    async def call(self, method: str, params: dict[str, Any], **kwargs: Any) -> dict[str, Any]:
        result = await self._real.call(method, params, **kwargs)
        if method == "machine.heartbeat.apply.v2":
            self.commit_seq = result["commit_seq"]
            result = {
                **result,
                "exact_replay": self._exact_replay,
                "shadow_reducer": {"status": "applied", "changed_heads": len(self._changed), "changed_session_ids": self._changed},
            }
        return result


def _session_wakes(sub) -> list[dict[str, Any]]:
    return [message.payload for message in sub.drain_nowait_messages()]


def test_heartbeat_that_changes_a_sessions_state_wakes_its_viewers(live_catalog, live_catalog_client, monkeypatch):
    """The state label is computed from heads only a heartbeat writes; a page that is not woken keeps the old label."""
    from zerg.routers import heartbeat as heartbeat_router
    from zerg.services.session_pubsub import TOPIC_TIMELINE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test
    from zerg.services.session_pubsub import topic_session

    reset_pubsub_for_test()
    changed, untouched = str(uuid4()), str(uuid4())
    real = heartbeat_router.get_catalogd_client()
    client = _ReducerResultClient(real, changed_session_ids=[changed])
    monkeypatch.setattr(heartbeat_router, "get_catalogd_client", lambda: client)
    bus = get_pubsub()
    with (
        bus.subscribe(topic_session(changed)) as viewer,
        bus.subscribe(topic_session(untouched)) as other,
        bus.subscribe(TOPIC_TIMELINE) as timeline,
    ):
        response = live_catalog_client.post("/agents/heartbeat", headers=_headers(live_catalog), json={"version": "wake"})
        assert response.status_code == 204, response.text
        wakes = _session_wakes(viewer)
        timeline_wakes = _session_wakes(timeline)
        assert _session_wakes(other) == []
    reset_pubsub_for_test()

    assert [(wake["kind"], wake["session_id"], wake["source"]) for wake in wakes] == [("runtime", changed, "machine_evidence")]
    # The commit the heads changed at, so a client can tell this wake's read from an older one.
    assert wakes[0]["catalog_commit_seq"] == int(client.commit_seq)
    assert [wake["session_id"] for wake in timeline_wakes] == [changed]


def test_heartbeat_that_changes_no_state_wakes_nobody(live_catalog, live_catalog_client, monkeypatch):
    from zerg.routers import heartbeat as heartbeat_router
    from zerg.services.session_pubsub import TOPIC_TIMELINE
    from zerg.services.session_pubsub import get_pubsub
    from zerg.services.session_pubsub import reset_pubsub_for_test

    reset_pubsub_for_test()
    real = heartbeat_router.get_catalogd_client()
    bus = get_pubsub()
    with bus.subscribe(TOPIC_TIMELINE) as timeline:
        # An ordinary heartbeat: the reducer replaced no head.
        response = live_catalog_client.post("/agents/heartbeat", headers=_headers(live_catalog), json={"version": "quiet"})
        assert response.status_code == 204, response.text
        # A resent heartbeat answered from its stored result woke its viewers the first time.
        replayed = _ReducerResultClient(real, changed_session_ids=[str(uuid4())], exact_replay=True)
        monkeypatch.setattr(heartbeat_router, "get_catalogd_client", lambda: replayed)
        response = live_catalog_client.post("/agents/heartbeat", headers=_headers(live_catalog), json={"version": "replayed"})
        assert response.status_code == 204, response.text
        wakes = _session_wakes(timeline)
    reset_pubsub_for_test()

    assert wakes == []


def test_heartbeat_shipping_progress_reaches_machine_health_route(live_catalog, live_catalog_client):
    device_id = "shipping-progress-machine"
    owner_id = live_catalog.create_user("owner@heartbeat-shipping.test")
    headers = {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id=device_id)}
    live_catalog_client.cookies.set(
        "longhouse_session",
        live_catalog.browser_cookie(owner_id=owner_id, email="owner@heartbeat-shipping.test"),
    )
    observed_at = datetime.now(UTC).isoformat()
    payload = {
        "version": "shipping-progress",
        "daemon_pid": 42,
        "last_ship_result": "ok",
        "spool_pending_count": 0,
        "spool_dead_count": 0,
        "ship_attempts_1h": 1,
        "ship_successes_1h": 1,
        "shipping_progress": {
            "pending_work": False,
            "stalled": False,
            "seconds_without_progress": 0,
            "observed_at": observed_at,
        },
    }

    response = live_catalog_client.post("/agents/heartbeat", headers=headers, json=payload)
    assert response.status_code == 204, response.text
    health = live_catalog_client.get(
        f"/observability/machines/health?device_id={device_id}&stale_after_seconds=3600",
    )
    assert health.status_code == 200, health.text
    assert health.json()["machines"][0]["status"] == "healthy"

    payload.pop("shipping_progress")
    response = live_catalog_client.post("/agents/heartbeat", headers=headers, json=payload)
    assert response.status_code == 204, response.text
    health = live_catalog_client.get(
        f"/observability/machines/health?device_id={device_id}&stale_after_seconds=3600",
    )
    assert health.status_code == 200, health.text
    assert health.json()["machines"][0]["status"] == "unknown"


def test_heartbeat_raw_health_allowlist_preserves_storage_and_recovery(live_catalog, live_catalog_client):
    device_id = "raw-health-allowlist-machine"
    owner_id = live_catalog.create_user("owner@heartbeat-raw-health.test")
    headers = {"X-Agents-Token": live_catalog.create_device_token(owner_id=owner_id, device_id=device_id)}
    live_catalog_client.cookies.set(
        "longhouse_session",
        live_catalog.browser_cookie(owner_id=owner_id, email="owner@heartbeat-raw-health.test"),
    )
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={
            "version": "raw-health-allowlist",
            "daemon_pid": 42,
            "spool_pending_count": 0,
            "spool_dead_count": 0,
            "ship_attempts_1h": 1,
            "ship_successes_1h": 1,
            "shipping_progress": {
                "pending_work": False,
                "stalled": False,
                "seconds_without_progress": 0,
                "observed_at": datetime.now(UTC).isoformat(),
            },
            "storage_v2_outbox": {
                "blocked_source_count": 2,
                "unresolved_blocked_source_count": 1,
            },
            "managed_launch_recovery": {
                "active_count": 0,
                "exhausted_count": 1,
                "scan_error": False,
            },
            "runtime_event_outbox": {
                "pending_count": 4,
                "pending_count_is_lower_bound": True,
                "inspected_count": 4,
                "saturated": True,
                "oldest_pending_at": "2026-06-20T00:00:00Z",
                "observed_at": "2026-06-20T01:00:00Z",
            },
        },
    )
    assert response.status_code == 204, response.text

    health = live_catalog_client.get(
        f"/observability/machines/health?device_id={device_id}&stale_after_seconds=3600",
    )
    assert health.status_code == 200, health.text
    machine = health.json()["machines"][0]
    assert machine["status"] == "broken"
    assert "storage_v2_sources_unresolved" in machine["reasons"]
    assert "managed_launch_recovery_exhausted" in machine["reasons"]
    reported = {
        "pending_count": 4,
        "pending_count_is_lower_bound": True,
        "inspected_count": 4,
        "saturated": True,
        "oldest_pending_at": "2026-06-20T00:00:00Z",
        "observed_at": "2026-06-20T01:00:00Z",
    }
    assert machine["runtime_event_outbox"] == reported

    # The Machine Agent surface Sauron's outbox watchdog polls serves the same.
    agents_health = live_catalog_client.get(
        "/agents/machines/health",
        params={"device_id": device_id, "stale_after_seconds": 3600},
        headers=headers,
    )
    assert agents_health.status_code == 200, agents_health.text
    assert agents_health.json()["machines"][0]["runtime_event_outbox"] == reported


def test_heartbeat_auth_disabled_honors_explicit_machine_identity(live_catalog):
    """A proxied dev heartbeat must use its explicit machine identity, not proxy IP."""
    live_catalog.create_user("owner@heartbeat-auth-disabled.test")
    machine_id = "coordination-native-ack-machine"
    with live_catalog.http_client(extra_overrides={verify_agents_caller: lambda: None}) as client:
        response = client.post(
            "/agents/heartbeat",
            headers={"X-Longhouse-Machine-Id": machine_id},
            json={"version": "auth-disabled", "daemon_pid": 42},
        )
    assert response.status_code == 204, response.text
    assert [row["device_id"] for row in _stamps()] == [machine_id]


def test_heartbeat_endpoint_appends_history_rows(live_catalog, live_catalog_client):
    """Two POSTs append two stamps: a heartbeat is history, not an upsert."""

    headers = _headers(live_catalog)
    for pending in range(2):
        response = live_catalog_client.post(
            "/agents/heartbeat",
            headers=headers,
            json={
                "version": "0.5.0",
                "daemon_pid": 99,
                "spool_pending_count": pending,
                "parse_error_count_1h": 0,
                "disk_free_bytes": 1_000_000,
                "is_offline": False,
            },
        )
        assert response.status_code == 204, response.text

    assert [stamp["spool_pending"] for stamp in _stamps(DEVICE_ID)] == [0, 1]


def test_heartbeat_leaves_retention_to_catalogd_maintenance(live_catalog, live_catalog_client):
    """Stamps past retention are pruned by catalogd maintenance (prune_heartbeat_stamps), not by a heartbeat."""

    _seed_stamp(
        live_catalog,
        device_id=DEVICE_ID,
        received_at=datetime.now(UTC) - timedelta(days=31),
        version="0.4.0",
    )
    assert len(_stamps(DEVICE_ID)) == 1

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.5.0",
            "daemon_pid": 1,
            "spool_pending_count": 0,
            "parse_error_count_1h": 0,
            "disk_free_bytes": 0,
            "is_offline": False,
        },
    )
    assert response.status_code == 204, response.text

    assert sorted(stamp["version"] for stamp in _stamps(DEVICE_ID)) == ["0.4.0", "0.5.0"]


def test_heartbeat_endpoint_persists_transport_summary_fields(live_catalog, live_catalog_client):
    """The stamp preserves the engine ship telemetry payload, minus local paths."""

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.5.0",
            "daemon_pid": 42,
            "last_ship_attempt_at": "2026-04-23T20:00:03Z",
            "last_ship_result": "rate_limited",
            "last_ship_latency_ms": 187,
            "last_ship_http_status": 429,
            "last_ship_error_kind": "rate_limited",
            "last_ship_error_message": "429: rate limited",
            "spool_pending_count": 7,
            "spool_dead_count": 2,
            "managed_launch_recovery": {
                "active_count": 1,
                "exhausted_count": 2,
            },
            "parse_error_count_1h": 2,
            "ship_attempts_1h": 12,
            "ship_successes_1h": 8,
            "ship_rate_limited_1h": 3,
            "ship_server_errors_1h": 1,
            "ship_payload_rejections_1h": 0,
            "ship_payload_too_large_1h": 0,
            "ship_retryable_client_errors_1h": 0,
            "ship_connect_errors_1h": 0,
            "ship_latency_p50_ms_1h": 140,
            "ship_latency_p95_ms_1h": 260,
            "ship_lanes": {
                "archive": {
                    "attempts_1h": 4,
                    "successes_1h": 3,
                    "backpressure_1h": 1,
                    "events_1h": 120,
                    "bytes_1h": 524288,
                    "events_per_sec_ewma_10s": 42.5,
                    "bytes_per_sec_ewma_10s": 131072.0,
                }
            },
            "adaptive_backlog_limiter": {"historical_cap": 3, "state": "steady"},
            "ship_scheduler": {"ready_scan": 7, "in_flight_scan": 1},
            "history_import": {
                "state": "inventory_ready",
                "inventory": {
                    "schema_version": 1,
                    "generation": 4,
                    "content_sha256": "a" * 64,
                    "observed_at": "2026-04-23T20:00:02Z",
                    "scan_duration_ms": 81,
                    "scan_error_count": 0,
                    "source_count": 2,
                    "source_bytes": 300,
                    "wal_bytes": 0,
                    "footprint_bytes": 300,
                    "providers": [
                        {
                            "provider": "claude",
                            "source_count": 2,
                            "source_bytes": 300,
                            "wal_bytes": 0,
                            "footprint_bytes": 300,
                            "oldest_modified_at_ms": 10,
                            "newest_modified_at_ms": 20,
                            "path": "/must/not/survive",
                        }
                    ],
                },
            },
            "events_per_sec_ewma_10s": 12.5,
            "bytes_per_sec_ewma_10s": 65536.0,
            "disk_free_bytes": 50_000_000,
            "is_offline": False,
        },
    )
    assert response.status_code == 204, response.text

    stamp = _one_stamp()
    raw = json.loads(stamp["raw_json"])
    assert stamp["last_ship_attempt_at"] is not None
    # SQLite drops timezone info on round-trip; Postgres preserves UTC.
    assert _naive(stamp["last_ship_attempt_at"]) == datetime(2026, 4, 23, 20, 0, 3)
    assert stamp["last_ship_result"] == "rate_limited"
    assert stamp["last_ship_latency_ms"] == 187
    assert stamp["last_ship_http_status"] == 429
    assert stamp["spool_dead"] == 2
    assert stamp["ship_attempts_1h"] == 12
    assert stamp["ship_successes_1h"] == 8
    assert stamp["ship_rate_limited_1h"] == 3
    assert stamp["ship_server_errors_1h"] == 1
    assert stamp["ship_payload_rejections_1h"] == 0
    assert stamp["ship_payload_too_large_1h"] == 0
    assert stamp["ship_retryable_client_errors_1h"] == 0
    assert stamp["ship_connect_errors_1h"] == 0
    assert stamp["ship_latency_p50_ms_1h"] == 140
    assert stamp["ship_latency_p95_ms_1h"] == 260
    assert raw["last_ship_attempt_at"] == "2026-04-23T20:00:03Z"
    assert raw["last_ship_result"] == "rate_limited"
    assert raw["adaptive_backlog_limiter"]["historical_cap"] == 3
    assert raw["ship_scheduler"]["ready_scan"] == 7
    assert raw["history_import"]["state"] == "inventory_ready"
    assert raw["managed_launch_recovery"] == {
        "active_count": 1,
        "exhausted_count": 2,
    }
    assert raw["history_import"]["inventory"]["generation"] == 4
    assert "path" not in raw["history_import"]["inventory"]["providers"][0]
    assert raw["last_ship_latency_ms"] == 187
    assert raw["last_ship_http_status"] == 429
    assert raw["last_ship_error_kind"] == "rate_limited"
    assert raw["last_ship_error_message"] == "429: rate limited"
    assert raw["spool_dead_count"] == 2
    assert raw["ship_attempts_1h"] == 12
    assert raw["ship_successes_1h"] == 8
    assert raw["ship_rate_limited_1h"] == 3
    assert raw["ship_latency_p50_ms_1h"] == 140
    assert raw["ship_latency_p95_ms_1h"] == 260
    assert raw["ship_lanes"]["archive"]["attempts_1h"] == 4
    assert raw["ship_lanes"]["archive"]["backpressure_1h"] == 1
    assert raw["ship_lanes"]["archive"]["bytes_per_sec_ewma_10s"] == 131072.0
    assert raw["events_per_sec_ewma_10s"] == 12.5
    assert raw["bytes_per_sec_ewma_10s"] == 65536.0


def test_heartbeat_legacy_omission_is_unavailable_and_invalid_inventory_soft_fails(live_catalog, live_catalog_client):
    from zerg.routers.heartbeat import HeartbeatIn
    from zerg.services.agent_heartbeat_health import build_machine_transport_health_summary

    headers = _headers(live_catalog)
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={"version": "legacy", "disk_free_bytes": 100, "is_offline": False},
    )
    assert response.status_code == 204, response.text

    stamp = _one_stamp()
    assert "history_import" not in json.loads(stamp["raw_json"])
    summary = build_machine_transport_health_summary(
        SimpleNamespace(**stamp),
        stale_after_seconds=3600,
        now=stamp["received_at"].replace(tzinfo=UTC),
    )
    assert summary.history_import.state == "unavailable"

    explicit = HeartbeatIn.model_validate({"history_import": {"state": "discovering"}})
    assert explicit.history_import is not None
    assert explicit.history_import.state == "discovering"

    malformed = HeartbeatIn.model_validate(
        {
            "history_import": {
                "state": "inventory_ready",
                "inventory": {
                    "schema_version": 1,
                    "generation": 1,
                    "content_sha256": "a" * 64,
                    "observed_at": "2026-04-23T20:00:02Z",
                    "scan_duration_ms": 1,
                    "scan_error_count": 0,
                    "source_count": 2,
                    "source_bytes": 10,
                    "wal_bytes": 0,
                    "footprint_bytes": 10,
                    "providers": [
                        {
                            "provider": "claude",
                            "source_count": 1,
                            "source_bytes": 10,
                            "wal_bytes": 0,
                            "footprint_bytes": 10,
                        }
                    ],
                },
            }
        }
    )
    assert malformed.history_import is not None
    assert malformed.history_import.state == "unavailable"

    malformed_response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={
            "version": "current",
            "history_import": {
                "state": "inventory_ready",
                "inventory": {
                    "schema_version": 1,
                    "generation": 1,
                    "content_sha256": "a" * 64,
                    "observed_at": "2026-04-23T20:00:02Z",
                    "scan_duration_ms": 1,
                    "scan_error_count": 0,
                    "source_count": 2,
                    "source_bytes": 10,
                    "wal_bytes": 0,
                    "footprint_bytes": 10,
                    "providers": [],
                },
            },
        },
    )
    assert malformed_response.status_code == 204, malformed_response.text
    latest = _stamps(DEVICE_ID)[-1]
    assert json.loads(latest["raw_json"])["history_import"]["state"] == "unavailable"


def test_heartbeat_mixed_unit_history_progress_is_typed_and_path_free():
    from zerg.routers.heartbeat import HeartbeatIn

    history_import = {
        "state": "importing",
        "inventory": {
            "schema_version": 1,
            "generation": 1,
            "content_sha256": "a" * 64,
            "observed_at": "2026-07-21T10:00:00Z",
            "scan_duration_ms": 10,
            "scan_error_count": 0,
            "source_count": 2,
            "source_bytes": 6_000,
            "wal_bytes": 0,
            "footprint_bytes": 6_000,
            "providers": [
                {
                    "provider": "codex",
                    "source_count": 1,
                    "source_bytes": 1_000,
                    "wal_bytes": 0,
                    "footprint_bytes": 1_000,
                },
                {
                    "provider": "opencode",
                    "source_count": 1,
                    "source_bytes": 5_000,
                    "wal_bytes": 0,
                    "footprint_bytes": 5_000,
                },
            ],
        },
        "progress": {
            "acknowledged_source_bytes": 600,
            "remaining_source_bytes": 600,
            "acknowledged_records": 27,
            "remaining_records": 3,
            "pending_outbox_count": 1,
            "pending_outbox_bytes": 100,
            "blocked_source_count": 0,
            "blocked_bytes": 0,
            "percent_complete": 99,
            "providers": [
                {
                    "provider": "codex",
                    "unit": "bytes",
                    "inventory_source_count": 1,
                    "inventory_source_bytes": 1_000,
                    "tracked_source_count": 1,
                    "complete_source_count": 0,
                    "observed_units": 1_200,
                    "acknowledged_units": 600,
                    "remaining_units": 600,
                    "exact_total": False,
                    "inventory_coverage_complete": False,
                    "path": "/must/not/survive",
                },
                {
                    "provider": "opencode",
                    "unit": "records",
                    "inventory_source_count": 1,
                    "inventory_source_bytes": 5_000,
                    "tracked_source_count": 2,
                    "complete_source_count": 1,
                    "observed_units": 30,
                    "acknowledged_units": 27,
                    "remaining_units": 3,
                    "exact_total": False,
                    "inventory_coverage_complete": False,
                },
            ],
        },
    }

    parsed = HeartbeatIn.model_validate({"history_import": history_import})
    assert parsed.history_import is not None
    assert parsed.history_import.state == "importing"
    assert parsed.history_import.progress is not None
    assert parsed.history_import.progress.remaining_source_bytes == 600
    assert parsed.history_import.progress.remaining_records == 3
    encoded = parsed.history_import.model_dump(mode="json", exclude_none=True)
    assert "percent_complete" not in encoded["progress"]
    assert "path" not in encoded["progress"]["providers"][0]
    invalid_current = HeartbeatIn.model_validate({"history_import": {**history_import, "state": "current"}})
    assert invalid_current.history_import is not None
    assert invalid_current.history_import.state == "unavailable"

    current_progress = {
        **history_import["progress"],
        "acknowledged_source_bytes": 1_000,
        "remaining_source_bytes": 0,
        "acknowledged_records": 30,
        "remaining_records": 0,
        "pending_outbox_count": 0,
        "pending_outbox_bytes": 0,
        "providers": [
            {
                **history_import["progress"]["providers"][0],
                "observed_units": 1_000,
                "acknowledged_units": 1_000,
                "remaining_units": 0,
                "complete_source_count": 1,
                "exact_total": True,
                "inventory_coverage_complete": True,
            },
            {
                **history_import["progress"]["providers"][1],
                "acknowledged_units": 30,
                "remaining_units": 0,
                "complete_source_count": 2,
                "inventory_coverage_complete": True,
            },
        ],
    }
    accepted_current = HeartbeatIn.model_validate(
        {
            "history_import": {
                **history_import,
                "state": "current",
                "progress": current_progress,
            }
        }
    )
    assert accepted_current.history_import is not None
    assert accepted_current.history_import.state == "current"


# ---------------------------------------------------------------------------
# Typed machine evidence
# ---------------------------------------------------------------------------


def test_heartbeat_accepts_and_retains_typed_machine_evidence_without_reducing_it(live_catalog, live_catalog_client):
    evidence = _machine_evidence_payload()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={"version": "phase-2", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.status_code == 204, response.text
    assert response.headers["x-longhouse-machine-evidence"] == "unsupported_schema"

    # Evidence travels as its own field and is deliberately NOT duplicated into
    # the stamp's size-capped forensic copy: a machine whose evidence outgrew
    # that cap used to have every heartbeat refused, which reads as a machine
    # that went offline.
    retained = json.loads(_one_stamp()["raw_json"])
    assert "machine_evidence" not in retained
    assert retained["version"] == "phase-2"
    # Typed control evidence is validation-only. It must not silently become a
    # second lifecycle/control reducer.
    assert _leases() == []


def test_heartbeat_lands_when_machine_evidence_outgrows_the_stamp_copy(live_catalog, live_catalog_client):
    """A large evidence payload must not cost the machine its liveness.

    Evidence used to ride the stamp's ``raw_json``, which catalogd validates
    against a 512 KiB cap. A real machine's evidence crossed that cap (hosted
    ``cinder`` on 2026-09-17 sent 562 KiB) and every heartbeat became a
    non-retryable catalog failure, so the machine read as offline for as long
    as its evidence stayed large.
    """

    evidence = _machine_evidence_payload()
    template = evidence["process"][0]
    evidence["process"] = [
        {**template, "provider": "codex", "pid": 1_000 + index, "cwd": f"/tmp/oversize/{index:05d}"} for index in range(2_000)
    ]
    assert len(json.dumps(evidence)) > 512 * 1024

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={"version": "oversize-evidence", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.headers["x-longhouse-machine-evidence"] == "unsupported_schema"
    assert response.status_code == 204, response.text

    stamp = _one_stamp()
    assert stamp["version"] == "oversize-evidence"
    assert "machine_evidence" not in json.loads(stamp["raw_json"])


def test_heartbeat_drops_evidence_over_the_transport_budget_and_still_lands(live_catalog, live_catalog_client, monkeypatch):
    headers = _headers(live_catalog)
    evidence = _machine_evidence_payload()
    # A budget this small stands in for a machine whose evidence outgrew the
    # real one; the heartbeat must still commit without it.
    monkeypatch.setattr("zerg.routers.heartbeat.MAX_MACHINE_EVIDENCE_BYTES", 256)

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={"version": "over-budget", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.headers["x-longhouse-machine-evidence"] == "oversize_evidence"
    assert response.status_code == 204, response.text

    stamp = _one_stamp()
    assert stamp["version"] == "over-budget"
    assert "machine_evidence" not in json.loads(stamp["raw_json"])
    assert _leases() == []

    # The drop is a counter, not only a log line: the 2026-09-17 outage ran for
    # twenty minutes because a refused heartbeat had no signal anyone watched.
    pytest.importorskip("prometheus_client")
    from prometheus_client import REGISTRY

    dropped = REGISTRY.get_sample_value(
        "agents_machine_evidence_dropped_total",
        {"reason": "oversize"},
    )
    assert dropped == 1


def test_heartbeat_budget_uses_normalized_size_not_raw_bytes(live_catalog, live_catalog_client, monkeypatch):
    """Whitespace in the raw body never decides the evidence budget.

    The raw evidence span is padded to twice the budget while its normalized
    serialization fits, so the evidence must still be accepted.
    """
    from zerg.machine_evidence import machine_evidence_bytes
    from zerg.routers.heartbeat import MachineEvidenceIn

    evidence = _machine_evidence_payload()
    normalized = MachineEvidenceIn.model_validate(evidence).model_dump(mode="json", exclude_none=True)
    legacy_size = machine_evidence_bytes(normalized)
    budget = legacy_size + 10
    compact_evidence = json.dumps(evidence, separators=(",", ":")).encode("utf-8")
    padded_evidence = b"{" + b" " * (2 * budget) + compact_evidence[1:]
    body = b'{"version":"budget-boundary","machine_evidence":' + padded_evidence + b"}"

    assert len(padded_evidence) > 2 * budget
    monkeypatch.setattr("zerg.routers.heartbeat.MAX_MACHINE_EVIDENCE_BYTES", budget)
    device_id = "boundary-evidence-machine"
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers={**_headers(live_catalog, device_id), "Content-Type": "application/json"},
        content=body,
    )

    assert response.status_code == 204, response.text
    # Schema v1 evidence reaches catalogd, which answers unsupported_schema; any
    # pre-catalog refusal (oversize, rejected) would name itself instead.
    assert response.headers["x-longhouse-machine-evidence"] == "unsupported_schema"
    assert _one_stamp(device_id)["version"] == "budget-boundary"


def test_heartbeat_accepts_reducer_grade_identity_without_promoting_authority(live_catalog, live_catalog_client):
    evidence = _machine_evidence_payload()
    evidence["schema_version"] = 2
    process = evidence["process"]
    assert isinstance(process, list)
    process[0]["observed_at"] = "2026-05-08T12:00:00+00:00"
    evidence["identities"] = [_process_identity(evidence)]

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={"version": "phase-2.5", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.status_code == 204, response.text

    retained = json.loads(_one_stamp()["raw_json"])
    assert "machine_evidence" not in retained
    assert len(validate_machine_evidence_identities(evidence)) == 1
    assert _leases() == []


def test_heartbeat_admits_omp_evidence_and_omp_process_exit_authority():
    from zerg.routers.heartbeat import HeartbeatIn

    session_id = str(uuid4())
    run_id = str(uuid4())
    connection_id = str(uuid4())
    generation = str(uuid4())
    observed_at = "2026-05-08T12:00:00Z"
    payload = HeartbeatIn.model_validate(
        {
            "machine_evidence": {
                "schema_version": 3,
                "observed_at": observed_at,
                "run": [
                    {
                        "authority_class": "exact_process_exit",
                        "provider": "omp",
                        "session_id": session_id,
                        "run_id": run_id,
                        "state": "ended",
                        "end_reason": "process_gone",
                        "process_role": "provider",
                        "pid": 4242,
                        "process_start_time": "Thu May  8 11:59:00 2026",
                        "boot_id": "macos:1777970400:0",
                        "source": "omp_helm_scan",
                        "observed_at": observed_at,
                    }
                ],
                "control": [
                    {
                        "authority_class": "provider_control",
                        "provider": "omp",
                        "session_id": session_id,
                        "run_id": run_id,
                        "provider_session_id": "omp-native",
                        "connection_id": connection_id,
                        "lease_generation": generation,
                        "ownership": "managed",
                        "state": "attached",
                        "lease_ttl_ms": 900000,
                        "granted_operations": ["send_input"],
                        "source": "omp_helm_scan",
                        "observed_at": observed_at,
                    }
                ],
                "continuation": [
                    {
                        "authority_class": "retained_launch_contract",
                        "provider": "omp",
                        "session_id": session_id,
                        "provider_session_id": "omp-native",
                        "cwd": "/tmp/omp",
                        "contract_state": "valid",
                        "observed_at": observed_at,
                        "valid_until": "2026-05-08T12:20:00Z",
                        "source": "managed_resume_contract_scan",
                        "raw_locator": "omp/" + session_id,
                    }
                ],
                "process_snapshot_scopes": [
                    {
                        "scope": "managed_state_files",
                        "complete": True,
                        "captured_at": observed_at,
                        "machine_boot_id": "macos:1777970400:0",
                        "source": "managed_provider_scan",
                    }
                ],
            }
        }
    )

    # The heartbeat parser treats evidence as opaque bulk data; it is typed
    # only when something is going to use it (`_accepted_machine_evidence`).
    evidence = payload.machine_evidence
    assert evidence is not None
    assert evidence["control"][0]["provider"] == "omp"
    assert evidence["continuation"][0]["provider"] == "omp"
    assert evidence["run"][0]["source"] == "omp_helm_scan"


@pytest.mark.parametrize("unavailable_reason", ("execution_owner_alive", "owner_unverifiable"))
def test_heartbeat_accepts_live_omp_owner_with_invalid_resume_reason(live_catalog, live_catalog_client, unavailable_reason):
    session_id = str(uuid4())
    _thread_id, run_id = _seed_open_run(session_id, provider="omp")
    connection_id = str(uuid4())
    lease_generation = str(uuid4())
    observed_at = datetime.now(UTC).replace(microsecond=0)
    control = {
        "authority_class": "provider_control",
        "provider": "omp",
        "session_id": session_id,
        "run_id": run_id,
        "provider_session_id": "omp-native",
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "ownership": "managed",
        "state": "attached",
        "terminal_attached": True,
        "bridge_status": "ready",
        "lease_ttl_ms": 900_000,
        "granted_operations": ["interrupt", "send_input", "terminate"],
        "source": "omp_helm_scan",
        "observed_at": observed_at.isoformat(),
    }
    continuation = {
        "authority_class": "retained_launch_contract",
        "provider": "omp",
        "session_id": session_id,
        "provider_session_id": "omp-native",
        "cwd": "/tmp/omp",
        "contract_state": "invalid",
        "unavailable_reason": unavailable_reason,
        "observed_at": observed_at.isoformat(),
        "valid_until": (observed_at + timedelta(minutes=20)).isoformat(),
        "source": "managed_resume_contract_scan",
        "raw_locator": f"omp/{session_id}",
    }
    evidence = {
        "schema_version": 3,
        "observed_at": observed_at.isoformat(),
        "control": [control],
        "continuation": [continuation],
        "identities": [
            {
                "fact_family": "control",
                "fact_index": 0,
                "subject_key": f"connection:{connection_id}:{lease_generation}",
                "source": control["source"],
                "source_epoch": lease_generation,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": "a" * 64,
                "evidence_hash": canonical_evidence_hash(control),
            }
        ],
    }
    engine = create_catalog_engine(catalogd_paths()[0])
    try:
        with engine.begin() as connection:
            connection.execute(
                LiveSessionConnection.__table__.insert().values(
                    run_id=run_id,
                    adapter_connection_id=None,
                    lease_generation=None,
                    control_plane="omp_helm_channel",
                    acquisition_kind="spawned_control",
                    state="attached",
                    device_id=DEVICE_ID,
                    can_send_input=1,
                    can_interrupt=1,
                    can_terminate=1,
                    can_tail_output=1,
                    can_resume=1,
                    acquired_at=observed_at,
                    last_health_at=observed_at,
                )
            )
    finally:
        engine.dispose()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={"version": "omp-owner-reason", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.status_code == 204, response.text
    assert response.headers["x-longhouse-machine-evidence"] == "applied"

    retained = json.loads(_one_stamp()["raw_json"])
    assert "machine_evidence" not in retained
    assert evidence["continuation"][0]["unavailable_reason"] == unavailable_reason
    connections = _catalog_rows(LiveSessionConnection.__table__)
    assert len(connections) == 1
    assert connections[0]["adapter_connection_id"] == connection_id
    assert connections[0]["lease_generation"] == lease_generation
    assert connections[0]["control_state"] == "attached"
    assert connections[0]["control_source"] == "omp_helm_scan"
    assert connections[0]["control_observed_at"] is not None


def test_heartbeat_applies_good_facts_when_one_fact_is_refused(live_catalog, live_catalog_client):
    """One fact the host will not accept costs that fact, not the envelope.

    2026-11-17: the engine labelled Antigravity exit facts with a source the
    host did not list, and the whole envelope -- every family, every provider
    on the machine -- was dropped on every heartbeat for 12 hours.
    """

    session_id = str(uuid4())
    _thread_id, run_id = _seed_open_run(session_id, provider="omp")
    connection_id = str(uuid4())
    lease_generation = str(uuid4())
    observed_at = datetime.now(UTC).replace(microsecond=0)
    control = {
        "authority_class": "provider_control",
        "provider": "omp",
        "session_id": session_id,
        "run_id": run_id,
        "provider_session_id": "omp-native",
        "connection_id": connection_id,
        "lease_generation": lease_generation,
        "ownership": "managed",
        "state": "attached",
        "terminal_attached": True,
        "bridge_status": "ready",
        "lease_ttl_ms": 900_000,
        "granted_operations": ["interrupt", "send_input", "terminate"],
        "source": "omp_helm_scan",
        "observed_at": observed_at.isoformat(),
    }
    bad_exit = {
        "authority_class": "exact_process_exit",
        "provider": "antigravity",
        "session_id": str(uuid4()),
        "run_id": str(uuid4()),
        "state": "ended",
        "end_reason": "process_gone",
        "process_role": "provider",
        "pid": 4242,
        "process_start_time": "Thu May  8 11:59:00 2026",
        "boot_id": "macos:1777970400:0",
        "source": "not_the_exit_authority",
        "observed_at": observed_at.isoformat(),
    }
    evidence = {
        "schema_version": 3,
        "observed_at": observed_at.isoformat(),
        "run": [bad_exit],
        "control": [control],
        "process_snapshot_scopes": [
            {
                "scope": "managed_state_files",
                "complete": True,
                "captured_at": observed_at.isoformat(),
                "machine_boot_id": "macos:1777970400:0",
                "source": "managed_provider_scan",
            }
        ],
        "identities": [
            {
                "fact_family": "run",
                "fact_index": 0,
                "subject_key": f"run:{bad_exit['run_id']}",
                "source": bad_exit["source"],
                "source_epoch": None,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": "c" * 64,
                "evidence_hash": canonical_evidence_hash(bad_exit),
            },
            {
                "fact_family": "control",
                "fact_index": 0,
                "subject_key": f"connection:{connection_id}:{lease_generation}",
                "source": control["source"],
                "source_epoch": lease_generation,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": "a" * 64,
                "evidence_hash": canonical_evidence_hash(control),
            },
        ],
    }

    engine = create_catalog_engine(catalogd_paths()[0])
    try:
        with engine.begin() as connection:
            connection.execute(
                LiveSessionConnection.__table__.insert().values(
                    run_id=run_id,
                    adapter_connection_id=None,
                    lease_generation=None,
                    control_plane="omp_helm_channel",
                    acquisition_kind="spawned_control",
                    state="attached",
                    device_id=DEVICE_ID,
                    can_send_input=1,
                    can_interrupt=1,
                    can_terminate=1,
                    can_tail_output=1,
                    can_resume=1,
                    acquired_at=observed_at,
                    last_health_at=observed_at,
                )
            )
    finally:
        engine.dispose()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={"version": "partial-evidence", "daemon_pid": 42, "machine_evidence": evidence},
    )
    assert response.status_code == 204, response.text
    assert response.headers["x-longhouse-machine-evidence"] == "partial"
    refused = json.loads(response.headers["x-longhouse-machine-evidence-refused"])
    assert refused["refused"] == 1
    assert refused["groups"] == [
        {
            "family": "run",
            "provider": "antigravity",
            "source": "not_the_exit_authority",
            "reason": "machine evidence run source is not the provider execution-owner authority",
            "count": 1,
        }
    ]
    connections = _catalog_rows(LiveSessionConnection.__table__)
    assert len(connections) == 1
    assert connections[0]["adapter_connection_id"] == connection_id
    assert connections[0]["lease_generation"] == lease_generation
    assert connections[0]["control_state"] == "attached"
    assert connections[0]["control_observed_at"] is not None


def test_heartbeat_lands_and_drops_machine_evidence_it_cannot_use(live_catalog, live_catalog_client):
    """Unusable evidence costs evidence, never the machine's liveness.

    Every payload here was refused with a 422 before this contract: one bad
    evidence document silenced the machine it came from, and a machine that
    stops beating reads as offline to every client.
    """

    headers = _headers(live_catalog)
    invalid_evidence = []

    unknown_schema = _machine_evidence_payload()
    unknown_schema["schema_version"] = 4
    invalid_evidence.append(unknown_schema)

    mismatched_identity = _machine_evidence_payload()
    mismatched_identity["schema_version"] = 2
    mismatched_identity["identities"] = [
        {
            "fact_family": "process",
            "fact_index": 0,
            "subject_key": "process:codex:boot:101:start",
            "source": "wrong_source",
            "sequenced": False,
            "dedupe_key": "a" * 64,
            "evidence_hash": "b" * 64,
        }
    ]
    invalid_evidence.append(mismatched_identity)

    forged_hash = _machine_evidence_payload()
    forged_hash["schema_version"] = 2
    forged_identity = _process_identity(forged_hash)
    forged_identity["evidence_hash"] = "b" * 64
    forged_hash["identities"] = [forged_identity]
    invalid_evidence.append(forged_hash)

    mismatched_subject = _machine_evidence_payload()
    mismatched_subject["schema_version"] = 2
    subject_identity = _process_identity(mismatched_subject)
    subject_identity["subject_key"] = "process:" + "0" * 64 + ":codex:" + "0" * 64 + ":100:" + "0" * 64
    mismatched_subject["identities"] = [subject_identity]
    invalid_evidence.append(mismatched_subject)

    invalid_pid = _machine_evidence_payload()
    process = invalid_pid["process"]
    assert isinstance(process, list)
    process[0]["pid"] = 0
    invalid_evidence.append(invalid_pid)

    # An Antigravity control claim used to be rejected here because the
    # Machine Agent had no scanner that could make one. It has since
    # 2026-08-20: the Helm launcher seeds a control identity and the hook
    # scanner emits the fact. What must still never happen is a Shadow
    # session producing one, and that is guarded where it belongs -- in the
    # engine, by a_shadow_antigravity_session_produces_no_control_fact_at_all.

    oversized = _machine_evidence_payload()
    oversized["process"] = [process[1]] * 2_049
    invalid_evidence.append(oversized)

    # Any JSON value: a machine that sends a list where a document belongs has
    # still told Longhouse it is alive.
    invalid_evidence.append([{"process": []}])
    invalid_evidence.append("not-a-document")

    # A bad fact costs that fact (its siblings are admitted fact by fact); a bad
    # envelope (unknown version, over the bounds, not a document) costs all of it.
    envelope_defects = {id(unknown_schema), id(oversized), id(invalid_evidence[-2]), id(invalid_evidence[-1])}
    for index, evidence in enumerate(invalid_evidence):
        response = live_catalog_client.post(
            "/agents/heartbeat",
            headers=headers,
            json={"version": f"phase-2-{index}", "daemon_pid": 42, "machine_evidence": evidence},
        )
        assert response.status_code == 204, response.text
        if id(evidence) in envelope_defects:
            assert response.headers["x-longhouse-machine-evidence"] == "rejected"
        else:
            assert response.headers["x-longhouse-machine-evidence"] != "applied"
            refused = json.loads(response.headers["x-longhouse-machine-evidence-refused"])
            assert refused["refused"] >= 1
            assert refused["groups"][0]["reason"]

    # Every heartbeat landed, none retained the evidence it could not use, and
    # none of that evidence reached the catalog as authority.
    stamps = _stamps()
    assert sorted(stamp["version"] for stamp in stamps) == [f"phase-2-{index}" for index in range(len(invalid_evidence))]
    assert all("machine_evidence" not in json.loads(stamp["raw_json"]) for stamp in stamps)
    assert _leases() == []
    from zerg.models.live_store import LiveResumeContract
    from zerg.models.live_store import LiveSessionState

    assert _catalog_rows(LiveSessionState.__table__) == []
    assert _catalog_rows(LiveResumeContract.__table__) == []


def test_heartbeat_rejects_null_resolved_sessions(live_catalog, live_catalog_client):
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": None,
        },
    )

    assert response.status_code == 422


# ---------------------------------------------------------------------------
# Managed control leases
# ---------------------------------------------------------------------------


def test_heartbeat_resolved_sessions_materialize_managed_control(live_catalog, live_catalog_client):
    session_id = uuid4()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [_resolved_managed_session(session_id, phase="thinking")],
        },
    )
    assert response.status_code == 204, response.text

    leases = _leases()
    assert len(leases) == 1
    lease = leases[0]
    assert lease["session_id"] == str(session_id)
    assert lease["provider"] == "codex"
    assert lease["state"] == "attached"
    assert lease["device_id"] == DEVICE_ID
    assert lease["machine_id"] == DEVICE_ID
    assert _lease_payload(lease)["control_state"] == "online"

    # The control materialization above is what this test is for. The stamp's
    # forensic copy no longer carries ``sessions``/``managed_sessions``: they
    # are per-session arrays that nothing reads back and that made the copy
    # grow without bound (see ``_UNBOUNDED_HEARTBEAT_FIELDS``). Process
    # identity round-trips are asserted through session facts, above and in
    # test_catalogd_heartbeat.py.
    raw = json.loads(_one_stamp()["raw_json"])
    assert "sessions" not in raw
    assert "managed_sessions" not in raw
    assert raw["version"] == "0.7.0"


def test_heartbeat_resolved_sessions_ignore_legacy_session_identity(live_catalog, live_catalog_client):
    resolved_session_id = uuid4()
    legacy_session_id = uuid4()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [_resolved_managed_session(resolved_session_id)],
            "managed_sessions": [_legacy_lease(legacy_session_id, provider="claude", machine_id="legacy-machine")],
        },
    )
    assert response.status_code == 204, response.text

    assert [(lease["session_id"], lease["provider"], lease["device_id"]) for lease in _leases()] == [
        (str(resolved_session_id), "codex", DEVICE_ID)
    ]


def test_heartbeat_resolved_managed_unknown_state_does_not_attach(live_catalog, live_catalog_client):
    session_id = uuid4()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [_resolved_managed_session(session_id, state="future_state")],
        },
    )
    assert response.status_code == 204, response.text

    leases = _leases()
    assert len(leases) == 1
    assert leases[0]["state"] == "future_state"
    payload = _lease_payload(leases[0])
    assert payload["control_state"] == "unknown"
    assert payload["reason"] == "unknown_lease_state"


def test_heartbeat_legacy_managed_sessions_still_materialize_control(live_catalog, live_catalog_client):
    session_id = uuid4()

    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=_headers(live_catalog),
        json={
            "version": "0.6.0",
            "daemon_pid": 42,
            "managed_sessions": [_legacy_lease(session_id, provider="claude", machine_id="self-reported-host")],
        },
    )
    assert response.status_code == 204, response.text

    leases = _leases()
    assert len(leases) == 1
    assert leases[0]["session_id"] == str(session_id)
    assert leases[0]["provider"] == "claude"
    assert leases[0]["state"] == "attached"
    # The payload names a different host than the device token that signed the
    # request. Identity comes from the token; machine_id is a label the client
    # asserts about itself and never an authority. Keeping the two values
    # distinct is the whole proof -- with both set to DEVICE_ID a server that
    # trusted machine_id would pass this test unchanged.
    assert leases[0]["device_id"] == DEVICE_ID
    assert leases[0]["machine_id"] == "self-reported-host"
    assert _lease_payload(leases[0])["control_state"] == "online"

    # This used to assert that ``phase`` and ``tool_name`` were stripped from
    # the retained lease. The whole ``managed_sessions`` array is now dropped
    # from the forensic copy, which satisfies that property outright.
    assert "managed_sessions" not in json.loads(_one_stamp()["raw_json"])


def _scope(
    *,
    captured_at: datetime,
    complete: bool = True,
    boot: str | None = "macos:test-boot:1",
    scope: str = "managed_state_files",
) -> dict:
    scope_value = {
        "scope": scope,
        "complete": complete,
        "captured_at": captured_at.isoformat(),
        "source": "managed_provider_scan",
    }
    if boot is not None:
        scope_value["machine_boot_id"] = boot
    return scope_value


def test_machine_scope_certificate_requires_a_current_single_boot_enumeration():
    """Absence authority is a claim about a moment, not a standing fact.

    A replayed or stalled projection must not certify a machine state that no
    longer exists, and two scopes from different boots describe no single
    machine state, so neither may authorise acting on absence.
    """

    from zerg.routers.heartbeat import MACHINE_SCOPE_MAX_AGE
    from zerg.routers.heartbeat import _machine_process_snapshot_complete

    now = datetime.now(UTC)
    fresh = {"process_snapshot_scopes": [_scope(captured_at=now - timedelta(seconds=5))]}
    assert _machine_process_snapshot_complete(fresh, "managed_state_files", received_at=now) is True

    stale = {"process_snapshot_scopes": [_scope(captured_at=now - MACHINE_SCOPE_MAX_AGE - timedelta(seconds=1))]}
    assert _machine_process_snapshot_complete(stale, "managed_state_files", received_at=now) is False

    undated = {"process_snapshot_scopes": [{**_scope(captured_at=now), "captured_at": ""}]}
    assert _machine_process_snapshot_complete(undated, "managed_state_files", received_at=now) is False

    ahead = {"process_snapshot_scopes": [_scope(captured_at=now + timedelta(minutes=5))]}
    assert _machine_process_snapshot_complete(ahead, "managed_state_files", received_at=now) is False

    bootless = {"process_snapshot_scopes": [_scope(captured_at=now, boot=None)]}
    assert _machine_process_snapshot_complete(bootless, "managed_state_files", received_at=now) is False

    mixed_boots = {
        "process_snapshot_scopes": [
            _scope(captured_at=now),
            _scope(captured_at=now, boot="macos:other-boot:9", scope="unmanaged_provider_processes"),
        ]
    }
    assert _machine_process_snapshot_complete(mixed_boots, "managed_state_files", received_at=now) is False

    partial = {"process_snapshot_scopes": [_scope(captured_at=now, complete=False)]}
    assert _machine_process_snapshot_complete(partial, "managed_state_files", received_at=now) is False


@pytest.mark.parametrize("scope_present", [False, True])
def test_heartbeat_only_complete_snapshot_detaches_missing_managed_control(live_catalog, live_catalog_client, scope_present):
    session_id = uuid4()
    headers = _headers(live_catalog)
    _thread_id, run_id = _seed_open_run(session_id)

    attach = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
    )
    assert attach.status_code == 204, attach.text
    assert _leases()[0]["state"] == "attached"

    partial_payload = {"version": "0.7.0", "daemon_pid": 42, "sessions": []}
    if scope_present:
        partial_payload["machine_evidence"] = _managed_snapshot_evidence(complete=False)
    partial = live_catalog_client.post("/agents/heartbeat", headers=headers, json=partial_payload)
    assert partial.status_code == 204, partial.text
    assert _leases()[0]["state"] == "attached"
    assert _lease_payload(_leases()[0])["control_state"] == "online"

    empty = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [],
            "machine_evidence": _managed_snapshot_evidence(complete=True),
        },
    )
    assert empty.status_code == 204, empty.text

    leases = _leases()
    assert len(leases) == 1
    assert leases[0]["state"] == "missing"
    payload = _lease_payload(leases[0])
    assert payload["control_state"] == "offline"
    assert payload["reason"] == "missing_from_snapshot"

    # Detaching control is not ending the run. A snapshot that omits a session
    # is evidence about the control path only -- the Machine Agent stopped
    # reporting it. Treating that silence as process exit is exactly the
    # "missing evidence invents a terminal state" failure, and it is what makes
    # a late phase signal look like a reopen. The run stays open, unjudged.
    runs = _catalog_rows(LiveSessionRun.__table__)
    assert [row["id"] for row in runs] == [str(run_id)]
    assert runs[0]["ended_at"] is None
    assert runs[0]["exit_status"] is None


@pytest.mark.parametrize("event_before_omission", [False, True])
def test_repeated_complete_omission_reconciles_late_runtime_observation(live_catalog, live_catalog_client, event_before_omission):
    session_id = uuid4()
    headers = _headers(live_catalog)
    _seed_open_run(session_id)
    attached = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
    )
    assert attached.status_code == 204, attached.text
    omitted = {
        "version": "0.7.0",
        "daemon_pid": 42,
        "sessions": [],
        "machine_evidence": _managed_snapshot_evidence(complete=True),
    }
    before_omission = datetime.now(UTC)
    first = live_catalog_client.post("/agents/heartbeat", headers=headers, json=omitted)
    assert first.status_code == 204, first.text
    assert _catalog_rows(LiveSession.__table__)[0]["state"] == "missing"

    observed = live_catalog_client.post(
        "/agents/runtime/events/batch",
        headers=headers,
        json={
            "events": [
                {
                    "runtime_key": runtime_key_for_session("codex", str(session_id)),
                    "session_id": str(session_id),
                    "provider": "codex",
                    "device_id": DEVICE_ID,
                    "source": "codex_bridge",
                    "kind": "phase_signal",
                    "phase": "running",
                    "occurred_at": (before_omission if event_before_omission else datetime.now(UTC)).isoformat(),
                    "dedupe_key": "late-runtime-after-omission",
                }
            ]
        },
    )
    assert observed.status_code == 200, observed.text
    assert observed.json()["accepted"] == 1
    expected_state = "missing" if event_before_omission else "observed"
    assert _catalog_rows(LiveSession.__table__)[0]["state"] == expected_state

    omitted["machine_evidence"] = _managed_snapshot_evidence(complete=True)
    second = live_catalog_client.post("/agents/heartbeat", headers=headers, json=omitted)
    assert second.status_code == 204, second.text
    assert _catalog_rows(LiveSession.__table__)[0]["state"] == "missing"
    assert _catalog_rows(LiveSessionRun.__table__)[0]["ended_at"] is None


def test_repeated_complete_omission_leaves_settled_missing_leases_untouched(live_catalog, live_catalog_client):
    session_id = uuid4()
    headers = _headers(live_catalog)
    _seed_open_run(session_id)
    attached = live_catalog_client.post(
        "/agents/heartbeat",
        headers=headers,
        json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
    )
    assert attached.status_code == 204, attached.text
    omitted = {
        "version": "0.7.0",
        "daemon_pid": 42,
        "sessions": [],
        "machine_evidence": _managed_snapshot_evidence(complete=True),
    }
    first = live_catalog_client.post("/agents/heartbeat", headers=headers, json=omitted)
    assert first.status_code == 204, first.text
    [settled] = _catalog_rows(LiveControlLease.__table__)
    assert settled["state"] == "missing"

    omitted["machine_evidence"] = _managed_snapshot_evidence(complete=True)
    second = live_catalog_client.post("/agents/heartbeat", headers=headers, json=omitted)
    assert second.status_code == 204, second.text
    [after] = _catalog_rows(LiveControlLease.__table__)
    assert after["state"] == "missing"
    assert after["heartbeat_at"] == settled["heartbeat_at"]
    assert after["payload_json"] == settled["payload_json"]


def test_heartbeat_empty_resolved_sessions_does_not_detach_other_device_control(live_catalog, live_catalog_client):
    """An empty snapshot speaks only for the device that sent it."""

    mine = uuid4()
    theirs = uuid4()
    tokens = _enroll(live_catalog, DEVICE_ID, "other-device")

    for device_id, session_id in ((DEVICE_ID, mine), ("other-device", theirs)):
        attach = live_catalog_client.post(
            "/agents/heartbeat",
            headers=tokens[device_id],
            json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
        )
        assert attach.status_code == 204, attach.text

    empty = live_catalog_client.post(
        "/agents/heartbeat",
        headers=tokens[DEVICE_ID],
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [],
            "machine_evidence": _managed_snapshot_evidence(complete=True),
        },
    )
    assert empty.status_code == 204, empty.text

    assert {lease["device_id"]: lease["state"] for lease in _leases()} == {
        DEVICE_ID: "missing",
        "other-device": "attached",
    }


@pytest.mark.parametrize("stale_report", ["attached", "omitted"])
def test_heartbeat_old_device_cannot_change_current_session_control(live_catalog, live_catalog_client, stale_report):
    session_id = uuid4()
    _thread_id, run_id = _seed_open_run(session_id)
    tokens = _enroll(live_catalog, DEVICE_ID, "old-device")
    for device_id in ("old-device", DEVICE_ID):
        response = live_catalog_client.post(
            "/agents/heartbeat",
            headers=tokens[device_id],
            json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
        )
        assert response.status_code == 204, response.text

    current = _catalog_rows(LiveSessionConnection.__table__)
    assert [(row["run_id"], row["device_id"], row["state"]) for row in current] == [(run_id, DEVICE_ID, "attached")]
    current_index = _catalog_rows(LiveSession.__table__)
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=tokens["old-device"],
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [_resolved_managed_session(session_id)] if stale_report == "attached" else [],
            "machine_evidence": _managed_snapshot_evidence(complete=True),
        },
    )
    assert response.status_code == 204, response.text
    assert _catalog_rows(LiveSessionConnection.__table__) == current
    assert _catalog_rows(LiveSession.__table__) == current_index
    assert {row["device_id"]: row["state"] for row in _leases()} == {
        DEVICE_ID: "attached",
        "old-device": "attached" if stale_report == "attached" else "missing",
    }
    run = _catalog_rows(LiveSessionRun.__table__)[0]
    assert run["host_id"] == DEVICE_ID
    assert run["ended_at"] is None


def test_old_device_omission_preserves_index_before_new_owner_heartbeat(live_catalog, live_catalog_client):
    session_id = uuid4()
    thread_id, old_run_id = _seed_open_run(session_id)
    tokens = _enroll(live_catalog, DEVICE_ID, "new-device")
    attached = live_catalog_client.post(
        "/agents/heartbeat",
        headers=tokens[DEVICE_ID],
        json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
    )
    assert attached.status_code == 204, attached.text
    prior_index = _catalog_rows(LiveSession.__table__)

    # Explicit resume established a new owner; its first heartbeat has not
    # arrived, so the singleton observation still belongs to the old device.
    new_run_id = str(uuid4())
    now = datetime.now(UTC)
    engine = create_catalog_engine(catalogd_paths()[0])
    try:
        with engine.begin() as connection:
            connection.execute(LiveSessionRun.__table__.update().where(LiveSessionRun.id == old_run_id).values(ended_at=now))
            connection.execute(
                LiveSessionRun.__table__.insert().values(
                    id=new_run_id,
                    thread_id=thread_id,
                    provider="codex",
                    host_id="new-device",
                    launch_origin="longhouse_spawned",
                    started_at=now,
                )
            )
    finally:
        engine.dispose()
    current_runs = _catalog_rows(LiveSessionRun.__table__)
    response = live_catalog_client.post(
        "/agents/heartbeat",
        headers=tokens[DEVICE_ID],
        json={
            "version": "0.7.0",
            "daemon_pid": 42,
            "sessions": [],
            "machine_evidence": _managed_snapshot_evidence(complete=True),
        },
    )
    assert response.status_code == 204, response.text
    assert _leases()[0]["state"] == "missing"
    assert _catalog_rows(LiveSession.__table__) == prior_index
    assert _catalog_rows(LiveSessionRun.__table__) == current_runs


def test_heartbeat_missing_managed_detach_can_be_disabled(monkeypatch):
    from tests_lite.live_catalog_harness import provision_live_catalog

    monkeypatch.setenv("LONGHOUSE_DISABLE_MISSING_MANAGED_LEASE_DETACH", "1")
    with provision_live_catalog() as live_catalog:
        with live_catalog.http_client() as live_catalog_client:
            session_id = uuid4()
            headers = _headers(live_catalog)

            attach = live_catalog_client.post(
                "/agents/heartbeat",
                headers=headers,
                json={"version": "0.7.0", "daemon_pid": 42, "sessions": [_resolved_managed_session(session_id)]},
            )
            assert attach.status_code == 204, attach.text

            empty = live_catalog_client.post(
                "/agents/heartbeat",
                headers=headers,
                json={
                    "version": "0.7.0",
                    "daemon_pid": 42,
                    "sessions": [],
                    "machine_evidence": _managed_snapshot_evidence(complete=True),
                },
            )
            assert empty.status_code == 204, empty.text

            leases = _leases()
            assert len(leases) == 1
            assert leases[0]["state"] == "attached"
    assert leases[0]["device_id"] == DEVICE_ID
