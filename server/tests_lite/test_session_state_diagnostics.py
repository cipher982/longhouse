from __future__ import annotations

import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace

from fastapi import FastAPI
from fastapi.testclient import TestClient

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.agents_state_diagnostics as diagnostics_router
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_token
from zerg.services.session_state_contract import PRESENTATION_POLICY_VERSION
from zerg.services.session_state_contract import STATE_CONTRACT_VERSION
from zerg.services.session_state_contract import SessionStateFacts
from zerg.services.session_state_diagnostics import compare_session_state_projections
from zerg.services.session_state_facts_projector import ShadowSessionStateProjection

NOW = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)


def _action(state: str = "available", reason: str | None = None) -> dict[str, str | None]:
    return {"state": state, "reason": reason}


def _control() -> dict[str, object]:
    return {
        "ownership": "owned",
        "connection": "connected",
        "connection_id": "connection-1",
        "lease_generation": "lease-1",
        "control_plane": None,
        "observed_at": NOW,
        "valid_until": NOW + timedelta(minutes=1),
        "actions": {
            "send_input": _action(),
            "interrupt": _action(),
            "terminate": _action("unavailable", "not_granted"),
            "reattach": _action("unavailable", "unsupported"),
            "resume": _action("unavailable", "unsupported"),
        },
    }


def _legacy() -> SessionStateFacts:
    return SessionStateFacts.model_validate(
        {
            "mode": "helm",
            "disposition": {"state": "open"},
            "activity": {
                "state": "executing",
                "raw_kind": "running",
                "tool": "Shell",
                "source": "provider_runtime",
                "observed_at": NOW,
                "valid_until": NOW + timedelta(minutes=1),
            },
            "control": _control(),
            "transcript": {"convergence": "unknown"},
            "host": {"state": "unknown"},
            "working_set": "open",
            "presentation": {},
        }
    )


def _shadow(*, activity_state: str = "executing", commit_seq: int = 12) -> ShadowSessionStateProjection:
    return ShadowSessionStateProjection.model_validate(
        {
            "commit_seq": commit_seq,
            "mode": "helm",
            "disposition": {"state": "open"},
            "activity": {
                "state": activity_state,
                "raw_kind": "running",
                "tool": "Shell",
                "source": "provider_runtime",
                "observed_at": NOW,
                "valid_until": NOW + timedelta(minutes=1),
            },
            "control": _control(),
        }
    )


def test_projection_parity_detects_version_and_presentation_key_divergence():
    state = _legacy().model_copy(update={"commit_seq": 12})
    matched = compare_session_state_projections(
        session_state=state,
        machine_payload={
            "commit_seq": "12",
            "state_contract_version": STATE_CONTRACT_VERSION,
            "presentation_policy_version": PRESENTATION_POLICY_VERSION,
            "presentation": {"primary": None, "access": None},
        },
    )
    assert matched.status == "matched"

    diverged = compare_session_state_projections(
        session_state=state,
        machine_payload={
            "commit_seq": "12",
            "state_contract_version": STATE_CONTRACT_VERSION + 1,
            "presentation_policy_version": PRESENTATION_POLICY_VERSION,
            "presentation": {"primary": {"key": "idle"}, "access": None},
        },
    )
    assert diverged.status == "diverged"
    assert diverged.mismatched_fields == ("state_contract_version", "primary_key")

    # Reading the constant everywhere removed the only case that exercised a
    # presentation-policy mismatch, which is the whole point of shipping the
    # field. Diverge it explicitly instead.
    stale_policy = compare_session_state_projections(
        session_state=state,
        machine_payload={
            "commit_seq": "12",
            "state_contract_version": STATE_CONTRACT_VERSION,
            "presentation_policy_version": PRESENTATION_POLICY_VERSION - 1,
            "presentation": {"primary": None, "access": None},
        },
    )
    assert stale_policy.status == "diverged"
    assert stale_policy.mismatched_fields == ("presentation_policy_version",)

    raced = compare_session_state_projections(
        session_state=state,
        machine_payload={
            "commit_seq": "13",
            "state_contract_version": STATE_CONTRACT_VERSION,
            "presentation_policy_version": PRESENTATION_POLICY_VERSION,
            "presentation": {"primary": None, "access": None},
        },
    )
    assert raced.status == "not_comparable"


def test_diagnostics_route_reports_only_canonical_serve_and_authorization(monkeypatch):
    session_id = "44444444-4444-4444-8444-444444444444"
    shadow = _shadow()
    monkeypatch.setattr(
        diagnostics_router,
        "shadow_session_state_snapshot",
        lambda requested_session_id, owner_id: {
            "found": True,
            "commit_seq": "12",
            "observed_at": NOW.isoformat(),
            "provider": "codex",
            "head_count": 2,
            "legacy_facts": {
                "catalog": {
                    "session_id": requested_session_id,
                    "launch_actor": "human_shell",
                    "launch_surface": "terminal",
                    "origin_kind": "managed_local",
                    "hidden_from_default_timeline": 0,
                    "user_hidden_from_timeline": 0,
                }
            },
            "heads": [],
        },
    )
    monkeypatch.setattr(
        diagnostics_router,
        "project_catalog_session_facts",
        lambda _facts, observed_at, **_kwargs: SimpleNamespace(session_state=_legacy().model_copy(update={"commit_seq": 12})),
    )
    monkeypatch.setattr(
        diagnostics_router,
        "project_shadow_session_state_facts",
        lambda **_kwargs: shadow,
    )
    monkeypatch.setattr(
        diagnostics_router,
        "project_machine_session_delta",
        lambda _session, *, commit_seq, canonical: {
            "commit_seq": str(commit_seq),
            "state_contract_version": STATE_CONTRACT_VERSION,
            "presentation_policy_version": PRESENTATION_POLICY_VERSION,
            "presentation": {"primary": None, "access": None},
        },
    )
    app = FastAPI()
    app.include_router(diagnostics_router.router, prefix="/api")
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(owner_id=7)
    app.dependency_overrides[require_single_tenant] = lambda: None

    response = TestClient(app).get(f"/api/agents/sessions/{session_id}/state-diagnostics")

    assert response.status_code == 200
    payload = response.json()
    assert payload["catalog_commit_seq"] == 12
    assert "comparison" not in payload
    assert payload["served_path"] == "canonical_session_detail"
    assert payload["authorization_path"] == "provider_scoped_canonical_control"
    assert "cutover_active" not in payload
    assert "authorization_cutover_active" not in payload
    assert payload["explain"]["commit_seq"] == 12
    assert payload["explain"]["state_contract_version"] == STATE_CONTRACT_VERSION
    assert payload["explain"]["presentation_policy_version"] == PRESENTATION_POLICY_VERSION
    assert payload["explain"]["presentation_keys"] == {
        "primary": None,
        "access": None,
        "transcript": None,
    }
    assert payload["explain"]["working_set"] == "open"
    assert payload["explain"]["launch_actor"] == "human_shell"
    assert payload["explain"]["launch_surface"] == "terminal"
    assert payload["explain"]["origin_kind"] == "managed_local"
    assert payload["explain"]["hidden_from_default_timeline"] is False
    assert payload["explain"]["user_hidden_from_timeline"] is False
    assert payload["explain"]["actions"]["send_input"] == {"state": "available", "reason": None}

    assert payload["explain"]["projection_parity"]["status"] == "matched"


def test_reducer_health_route_reports_failures_without_claiming_cutover(monkeypatch):
    monkeypatch.setattr(
        diagnostics_router,
        "shadow_session_state_health",
        lambda owner_id: {
            "found": True,
            "commit_seq": "21",
            "observed_at": NOW.isoformat(),
            "ingest_enabled": True,
            "parity_enabled": True,
            "storage": {
                "head_counts": {"activity": 4, "control": 2},
                "head_capacity_per_family": 2_048,
                "receipt_count": 8,
                "conflict_count": 1,
                "parity_delta_count": 2,
            },
            "recent_batches": {
                "sample_size": 3,
                "sample_limit": 100,
                "window_seconds": 900,
                "truncated": False,
                "newest_received_at": NOW.isoformat(),
                "oldest_received_at": (NOW - timedelta(seconds=2)).isoformat(),
                "malformed_results": 0,
                "reducer_status_counts": {"applied": 2, "failed": 1},
                "parity_status_counts": {"compared": 3},
                "changed_heads": 4,
                "duplicates": 2,
                "stale": 1,
                "conflicts": 1,
                "parity_deltas": 2,
                "parity_missing_heads": 0,
            },
        },
    )
    app = FastAPI()
    app.include_router(diagnostics_router.health_router, prefix="/api")
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(owner_id=7)
    app.dependency_overrides[require_single_tenant] = lambda: None

    response = TestClient(app).get("/api/agents/session-state/health")

    assert response.status_code == 200
    payload = response.json()
    assert payload["status"] == "degraded"
    assert payload["catalog_commit_seq"] == 21
    assert payload["projected_families"] == ["mode", "disposition", "launch", "run", "activity", "delegation", "control"]
    assert "transcript" in payload["unsupported_families"]
    assert "cutover_active" not in payload
    assert payload["contract"]["state_contract_version"] == STATE_CONTRACT_VERSION
    assert payload["contract"]["presentation_policy_version"] == PRESENTATION_POLICY_VERSION
    assert payload["contract"]["presentation_keys"]["primary"][-1] == "activity_unknown"
    assert len(payload["contract"]["fingerprint"]) == 64


def test_reducer_health_distinguishes_not_reducing_from_not_comparable(monkeypatch):
    snapshot = {
        "found": True,
        "commit_seq": "22",
        "observed_at": NOW.isoformat(),
        "ingest_enabled": True,
        "parity_enabled": True,
        "storage": {
            "head_counts": {},
            "head_capacity_per_family": 2_048,
            "receipt_count": 0,
            "conflict_count": 0,
            "parity_delta_count": 0,
        },
        "recent_batches": {
            "sample_size": 1,
            "sample_limit": 100,
            "window_seconds": 900,
            "truncated": False,
            "newest_received_at": NOW.isoformat(),
            "oldest_received_at": NOW.isoformat(),
            "malformed_results": 0,
            "reducer_status_counts": {"no_evidence": 1},
            "parity_status_counts": {"no_evidence": 1},
            "changed_heads": 0,
            "duplicates": 0,
            "stale": 0,
            "conflicts": 0,
            "parity_deltas": 0,
            "parity_missing_heads": 0,
        },
    }
    monkeypatch.setattr(diagnostics_router, "shadow_session_state_health", lambda owner_id: snapshot)
    app = FastAPI()
    app.include_router(diagnostics_router.health_router, prefix="/api")
    app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(owner_id=7)
    app.dependency_overrides[require_single_tenant] = lambda: None
    client = TestClient(app)

    assert client.get("/api/agents/session-state/health").json()["status"] == "not_reducing"

    snapshot["recent_batches"]["reducer_status_counts"] = {"applied": 1}
    snapshot["recent_batches"]["parity_status_counts"] = {"legacy_unavailable": 1}
    assert client.get("/api/agents/session-state/health").json()["status"] == "not_comparable"

    snapshot["parity_enabled"] = False
    snapshot["recent_batches"]["parity_status_counts"] = {"disabled": 1}
    assert client.get("/api/agents/session-state/health").json()["status"] == "not_comparable"
