from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta

import pytest

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.state_writer import read_typed_session_heads
from zerg.machine_evidence import canonical_evidence_hash
from zerg.services.agents.kernel_capabilities import KernelSessionCapabilities
from zerg.services.session_state_contract import SessionHostFacts
from zerg.services.session_state_contract import SessionTranscriptFacts
from zerg.services.session_state_facts_projector import ACTIVITY_OBSERVATION_LEASE
from zerg.services.session_state_facts_projector import CONTINUATION_RETENTION
from zerg.services.session_state_facts_projector import authorize_exact_control_fact
from zerg.services.session_state_facts_projector import project_served_session_state_facts
from zerg.services.session_state_facts_projector import project_shadow_session_state_facts

NOW = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)
CATALOG_FACTS = {
    "catalog": {
        "started_at": (NOW - timedelta(hours=1)).isoformat(),
        "closed_at": None,
        "origin_kind": None,
        "launch_surface": None,
    },
    "readiness": None,
    "latest_run": None,
    "connections": [],
}
RUN_CATALOG_FACTS = {
    **CATALOG_FACTS,
    "latest_run": {
        "id": "run-1",
        "started_at": (NOW - timedelta(minutes=5)).isoformat(),
        "ended_at": None,
    },
}
BOUND_CONTROL_CATALOG_FACTS = {
    **RUN_CATALOG_FACTS,
    "connections": [
        {
            "run_id": "run-1",
            "adapter_connection_id": "connection-1",
            "lease_generation": "lease-1",
            "control_plane": "codex_app_server",
            "acquisition_kind": "spawned_control",
            "state": "attached",
            "released_at": None,
        }
    ],
}


def _capabilities(**overrides) -> KernelSessionCapabilities:
    values = {
        "session_id": "session-1",
        "thread_id": "thread-1",
        "run_id": None,
        "connection_id": None,
        "control_plane": None,
        "connection_state": None,
        "control_label": "imported",
        "live_control_available": False,
        "host_reattach_available": False,
        "observe_only": False,
        "search_only": True,
        "can_send_input": False,
        "can_interrupt": False,
        "can_terminate": False,
        "can_tail_output": False,
        "can_resume": False,
    }
    values.update(overrides)
    return KernelSessionCapabilities(**values)


def _head(
    *,
    family: str,
    value: dict,
    source: str,
    source_epoch: str = "epoch-1",
    evidence_hash: str | None = None,
) -> dict:
    subject_key = (
        f"run:{value['run_id']}"
        if family in {"activity", "delegation"}
        else (
            f"connection:{value['connection_id']}:{value['lease_generation']}" if family == "control" else f"resume:{value['session_id']}"
        )
    )
    return {
        "family": family,
        "session_id": value["session_id"],
        "subject_key": subject_key,
        "source": source,
        "source_epoch": source_epoch,
        "evidence_hash": evidence_hash or canonical_evidence_hash(value),
        "value_json": json.dumps(value),
        "valid_until": value.get("valid_until"),
        # Every stored head carries the receipt the reducer stamped on it, and
        # the activity lease is anchored to that. A fixture without one is a head
        # no producer can emit.
        "received_at": value.get("observed_at"),
    }


def _activity(*, observed_at: datetime, valid_until: datetime, source: str = "provider_a", kind: str = "running") -> dict:
    return _head(
        family="activity",
        source=source,
        value={
            "authority_class": "provider_runtime",
            "provider": "codex",
            "session_id": "session-1",
            "run_id": "run-1",
            "kind": kind,
            "raw_kind": kind,
            "tool_name": "Shell",
            "source": source,
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        },
    )


def _control(*, observed_at: datetime, state: str = "attached", grants: list[str] | None = None) -> dict:
    return _head(
        family="control",
        source="provider_control",
        value={
            "authority_class": "provider_control",
            "provider": "codex",
            "session_id": "session-1",
            "run_id": "run-1",
            "connection_id": "connection-1",
            "lease_generation": "lease-1",
            "granted_operations": grants or [],
            "state": state,
            "lease_ttl_ms": 60_000,
            "source": "provider_control",
            "observed_at": observed_at.isoformat(),
        },
    )


def _resume_continuation(
    *,
    observed_at: datetime = NOW,
    contract_state: str = "valid",
    unavailable_reason: str | None = None,
) -> dict:
    return {
        "authority_class": "retained_launch_contract",
        "provider": "codex",
        "session_id": "session-1",
        "provider_session_id": "provider-thread-1",
        "cwd": "/repo",
        "contract_state": contract_state,
        "unavailable_reason": unavailable_reason,
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/codex/session-1.json",
        "observed_at": observed_at.isoformat(),
        "valid_until": (observed_at + timedelta(minutes=20)).isoformat(),
    }


def _resume_projection(
    *,
    heads: list[dict],
    now: datetime = NOW,
    host_state: str = "online",
    starting: bool = False,
):
    latest_run = (
        None
        if starting
        else {
            "id": "run-1",
            "started_at": (NOW - timedelta(minutes=10)).isoformat(),
            "ended_at": None,
        }
    )
    catalog_facts = {
        "catalog": {
            "provider": "codex",
            "cwd": "/repo",
            "started_at": (NOW - timedelta(hours=1)).isoformat(),
            "origin_kind": None,
            "launch_surface": "terminal",
        },
        "readiness": {
            "state": "pending" if starting else "adopted",
            "execution_lifetime": "live_control",
        },
        "latest_run": latest_run,
        "connections": [
            {
                "run_id": "run-1",
                "adapter_connection_id": "connection-1",
                "lease_generation": "lease-1",
                "control_plane": "codex_app_server",
                "acquisition_kind": "spawned_control",
                "state": "attached",
                "released_at": None,
            }
        ],
        "resume": {"provider_session_id": "provider-thread-1"},
    }
    return project_served_session_state_facts(
        session_id="session-1",
        commit_seq=87,
        catalog_facts=catalog_facts,
        heads=heads,
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=now),
        host=SessionHostFacts(state=host_state, observed_at=now),
        now=now,
    )


def _run_projection(*, heads: list[dict], now: datetime, catalog_facts: dict | None = None):
    return project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=7,
        catalog_facts=catalog_facts or RUN_CATALOG_FACTS,
        heads=heads,
        now=now,
    )


def test_run_lifecycle_follows_current_evidence_not_the_open_row():
    """An unterminated run is `running` only while an evidence axis claims it.

    The row records that an execution attempt happened; the claim is the lease,
    activity window or launch attempt. Reporting `running` from `ended_at IS
    NULL` alone is what made a wrapper killed in the night look like work in
    progress for two days, and is why the run axis now summarises the others.
    """

    current = _run_projection(
        heads=[_control(observed_at=NOW)],
        now=NOW + timedelta(seconds=2),
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
    )
    assert current.run is not None
    assert current.run.lifecycle == "running"

    lapsed = _run_projection(
        heads=[_control(observed_at=NOW - timedelta(minutes=5))],
        now=NOW,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
    )
    assert lapsed.run is not None
    assert lapsed.run.lifecycle == "unknown"
    # Absence of evidence is not an end: nothing here observed the run stop.
    assert lapsed.run.ended_at is None
    assert lapsed.run.end_reason is None

    silent = _run_projection(heads=[], now=NOW)
    assert silent.run is not None
    assert silent.run.lifecycle == "unknown"

    executing = _run_projection(
        heads=[_activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=5))],
        now=NOW + timedelta(seconds=2),
    )
    assert executing.run is not None
    assert executing.run.lifecycle == "running"


def test_run_lifecycle_stays_ended_and_outranks_current_evidence():
    ended = {
        **RUN_CATALOG_FACTS,
        "latest_run": {
            "id": "run-1",
            "started_at": (NOW - timedelta(minutes=5)).isoformat(),
            "ended_at": NOW.isoformat(),
            "exit_status": "process_gone",
        },
    }
    projection = _run_projection(
        heads=[_control(observed_at=NOW)],
        now=NOW + timedelta(seconds=2),
        catalog_facts={**ended, "connections": BOUND_CONTROL_CATALOG_FACTS["connections"]},
    )
    assert projection.run is not None
    assert projection.run.lifecycle == "ended"
    assert projection.run.end_reason == "process_gone"


def test_projector_selects_newest_unexpired_head_without_commit_or_receive_ranking():
    older = _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=5), source="z-source")
    newer = _activity(
        observed_at=NOW + timedelta(seconds=1),
        valid_until=NOW + timedelta(minutes=5),
        source="a-source",
    )
    older["updated_commit_seq"] = 999
    older["received_at"] = NOW + timedelta(days=1)

    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=42,
        catalog_facts=RUN_CATALOG_FACTS,
        heads=[older, newer],
        now=NOW + timedelta(seconds=2),
    )

    assert projection.commit_seq == 42
    assert projection.activity.state == "executing"
    assert projection.activity.source == "a-source"
    assert projection.activity.tool == "Shell"
    assert projection.control is None
    assert projection.fact_sources["activity"].source == "a-source"
    assert projection.fact_sources["activity"].subject_key == "run:run-1"
    # The lease, not the declared window: freshness is whether the machine is
    # still reporting, and the newer head was received one second after NOW.
    assert projection.fact_sources["activity"].valid_until == NOW + timedelta(seconds=1) + ACTIVITY_OBSERVATION_LEASE
    assert "control" not in projection.fact_sources
    assert projection.mode == "shadow"
    assert projection.disposition.state == "open"
    assert projection.run is not None and projection.run.id == "run-1"
    assert "transcript" in projection.unsupported_families
    assert "presentation" in projection.unsupported_families


def test_projector_derives_durable_mode_disposition_launch_and_run_without_process_inference():
    ended_at = NOW - timedelta(minutes=1)
    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=43,
        catalog_facts={
            "catalog": {
                "started_at": (NOW - timedelta(hours=2)).isoformat(),
                "closed_at": NOW.isoformat(),
                "close_reason": "user_closed",
                "origin_kind": "console",
                "launch_surface": "web",
            },
            "readiness": {
                "state": "adopted",
                "execution_lifetime": "one_shot",
                "error_code": None,
                "error_message": None,
            },
            "latest_run": {
                "id": "run-1",
                "launch_origin": "longhouse_spawned",
                "started_at": (NOW - timedelta(hours=1)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "completed",
            },
            "connections": [],
        },
        heads=[],
        now=NOW,
    )

    assert projection.mode == "console"
    assert projection.disposition.state == "closed"
    assert projection.disposition.closed_at == NOW
    assert projection.launch is not None and projection.launch.state == "adopted"
    assert projection.run is not None and projection.run.lifecycle == "ended"
    assert projection.run.id == "run-1"
    assert projection.run.ended_at == ended_at
    assert projection.run.end_reason == "completed"
    assert projection.activity.state == "unknown"
    assert projection.control is None


def test_projector_derives_helm_and_starting_from_durable_launch_facts():
    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=44,
        catalog_facts={
            "catalog": {
                "started_at": NOW.isoformat(),
                "closed_at": None,
                "origin_kind": None,
                "launch_surface": None,
            },
            "readiness": {"state": "dispatched", "execution_lifetime": "live_control"},
            "latest_run": None,
            "connections": [],
        },
        heads=[],
        now=NOW,
    )

    assert projection.mode == "helm"
    assert projection.launch is not None and projection.launch.state == "dispatched"
    assert projection.run is not None and projection.run.lifecycle == "starting"
    assert projection.run.started_at == NOW


def test_projector_expires_activity_and_derives_control_lease_from_ttl():
    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=9,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=1)),
            _control(observed_at=NOW, grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt", "terminate"},
        now=NOW + timedelta(seconds=30),
    )

    assert projection.activity.state == "unknown"
    assert projection.activity.raw_kind == "running"
    assert projection.activity.tool == "Shell"
    assert projection.activity.observed_at == NOW
    assert projection.activity.valid_until == NOW + ACTIVITY_OBSERVATION_LEASE
    assert projection.fact_sources["activity"].source == "provider_a"
    assert projection.control is not None
    assert projection.control.connection == "connected"
    assert projection.control.connection_id == "connection-1"
    assert projection.control_run_id == "run-1"
    assert projection.control.valid_until == NOW + timedelta(seconds=60)
    assert projection.fact_sources["control"].source == "provider_control"
    assert projection.fact_sources["control"].subject_key == "connection:connection-1:lease-1"
    assert projection.control.actions.send_input.state == "available"
    assert projection.control.actions.interrupt.state == "available"
    assert projection.control.actions.terminate.reason == "not_granted"
    assert projection.control.actions.resume.reason == "unsupported"

    expired = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=9,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[_control(observed_at=NOW, grants=["send_input"])],
        supported_operations={"send_input"},
        now=NOW + timedelta(seconds=60),
    )
    assert expired.control is None


def test_projector_rejects_heads_not_bound_to_durable_run_and_connection():
    wrong_run_activity = _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1))
    wrong_run_value = json.loads(wrong_run_activity["value_json"])
    wrong_run_value["run_id"] = "run-old"
    wrong_run_activity.update(
        subject_key="run:run-old",
        value_json=json.dumps(wrong_run_value),
        evidence_hash=canonical_evidence_hash(wrong_run_value),
    )
    unbound_control = _control(observed_at=NOW, grants=["send_input"])

    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=10,
        catalog_facts=RUN_CATALOG_FACTS,
        heads=[wrong_run_activity, unbound_control],
        supported_operations={"send_input"},
        now=NOW,
    )

    assert projection.activity.state == "unknown"
    assert projection.control is None
    assert projection.fact_sources == {}
    assert projection.rejected_heads == 2
    assert projection.rejected_activity_heads == 1
    assert projection.rejected_control_heads == 1

    ended_run = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=11,
        catalog_facts={
            **BOUND_CONTROL_CATALOG_FACTS,
            "latest_run": {**RUN_CATALOG_FACTS["latest_run"], "ended_at": NOW.isoformat()},
        },
        heads=[_activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1)), unbound_control],
        supported_operations={"send_input"},
        now=NOW,
    )
    assert ended_run.rejected_activity_heads == 1
    assert ended_run.rejected_control_heads == 1
    assert ended_run.control is None

    released_connection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=12,
        catalog_facts={
            **BOUND_CONTROL_CATALOG_FACTS,
            "connections": [{**BOUND_CONTROL_CATALOG_FACTS["connections"][0], "state": "released", "released_at": NOW.isoformat()}],
        },
        heads=[unbound_control],
        supported_operations={"send_input"},
        now=NOW,
    )
    assert released_connection.rejected_control_heads == 1
    assert released_connection.control is None


def test_projector_rejects_late_old_run_control_after_a_new_run_is_active():
    late_old = _control(observed_at=NOW, grants=["send_input"])
    old_value = json.loads(late_old["value_json"])
    old_value.update(
        {
            "run_id": "run-old",
            "connection_id": "connection-old",
            "lease_generation": "lease-old",
        }
    )
    late_old.update(
        subject_key="connection:connection-old:lease-old",
        value_json=json.dumps(old_value),
        evidence_hash=canonical_evidence_hash(old_value),
    )
    new_run_facts = {
        **BOUND_CONTROL_CATALOG_FACTS,
        "latest_run": {
            "id": "run-new",
            "started_at": NOW.isoformat(),
            "ended_at": None,
        },
        "connections": [
            {
                **BOUND_CONTROL_CATALOG_FACTS["connections"][0],
                "run_id": "run-new",
            }
        ],
    }

    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=13,
        catalog_facts=new_run_facts,
        heads=[late_old],
        supported_operations={"send_input"},
        now=NOW,
    )

    assert projection.control is None
    assert projection.control_run_id is None
    assert projection.rejected_control_heads == 1


def test_projector_rejects_terminal_connection_without_release_timestamp():
    terminal_connection_facts = {
        **BOUND_CONTROL_CATALOG_FACTS,
        "connections": [{**BOUND_CONTROL_CATALOG_FACTS["connections"][0], "state": "ended", "released_at": None}],
    }
    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=14,
        catalog_facts=terminal_connection_facts,
        heads=[_control(observed_at=NOW, grants=["send_input"])],
        supported_operations={"send_input"},
        now=NOW,
    )

    assert projection.control is None
    assert projection.rejected_control_heads == 1


def test_projector_uses_stable_source_coordinate_for_exact_timestamp_tie():
    first = _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1), source="a-source")
    second = _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1), source="z-source")

    forward = project_shadow_session_state_facts(
        session_id="session-1", commit_seq=1, catalog_facts=RUN_CATALOG_FACTS, heads=[first, second], now=NOW
    )
    reverse = project_shadow_session_state_facts(
        session_id="session-1", commit_seq=1, catalog_facts=RUN_CATALOG_FACTS, heads=[second, first], now=NOW
    )

    assert forward.activity.source == reverse.activity.source == "z-source"


def test_projector_skips_corrupt_or_cross_session_heads_without_granting_control():
    valid = _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1))
    cross_session = _control(observed_at=NOW, grants=["send_input"])
    cross_session["value_json"] = json.dumps({**json.loads(cross_session["value_json"]), "session_id": "session-2"})
    malformed = {**_control(observed_at=NOW), "value_json": "{"}
    indexed_other_session = {**_control(observed_at=NOW), "session_id": "session-2"}
    missing_source = _control(observed_at=NOW)
    missing_source_value = {**json.loads(missing_source["value_json"]), "source": None}
    missing_source.update(
        source=None,
        value_json=json.dumps(missing_source_value),
        evidence_hash=canonical_evidence_hash(missing_source_value),
    )

    projection = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=3,
        catalog_facts=RUN_CATALOG_FACTS,
        heads=[cross_session, malformed, indexed_other_session, missing_source, valid],
        supported_operations={"send_input"},
        now=NOW,
    )

    assert projection.activity.state == "executing"
    assert projection.control is None
    assert projection.rejected_heads == 4


def test_session_head_read_and_projection_share_fact_commit_snapshot(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    value = {
        "authority_class": "provider_runtime",
        "provider": "codex",
        "session_id": "session-1",
        "run_id": "run-1",
        "kind": "idle",
        "raw_kind": "idle",
        "source": "provider_runtime",
        "observed_at": NOW.isoformat(),
        "valid_until": (NOW + timedelta(minutes=1)).isoformat(),
    }
    fact = ReducerFact(
        family="activity",
        subject_key="run:run-1",
        source="provider_runtime",
        source_epoch="run-1",
        source_seq=1,
        dedupe_key="b" * 64,
        evidence_hash=canonical_evidence_hash(value),
        value=value,
        observed_at=NOW,
        session_id="session-1",
        valid_until=NOW + timedelta(minutes=1),
    )
    with engine.begin() as connection:
        expected_commit_seq = _advance_commit_seq(connection, NOW)
        apply_state_from_facts(connection, [fact], received_at=NOW, commit_seq=expected_commit_seq)
    with engine.connect() as connection:
        connection.exec_driver_sql("BEGIN")
        query_plan = connection.exec_driver_sql(
            "EXPLAIN QUERY PLAN SELECT * FROM live_session_state WHERE session_id = ?",
            ("session-1",),
        ).all()
        commit_seq, heads = read_typed_session_heads(connection, session_id="session-1")
        projection = project_shadow_session_state_facts(
            session_id="session-1",
            commit_seq=commit_seq,
            catalog_facts=RUN_CATALOG_FACTS,
            heads=heads,
            now=NOW,
        )
        connection.rollback()

    assert commit_seq == expected_commit_seq == projection.commit_seq
    assert projection.activity.state == "quiescent"
    assert heads and isinstance(heads[0]["value"], dict)
    assert "value_json" not in heads[0]
    assert any("sqlite_autoindex_live_session_state" in str(row) or "USING INDEX" in str(row) for row in query_plan)


def test_served_projector_assembles_full_contract_at_snapshot_commit():
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=81,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1)),
            _control(observed_at=NOW, grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt", "terminate"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.commit_seq == 81
    assert served.mode == "helm"
    assert served.activity.state == "executing"
    assert served.control.connection_id == "connection-1"
    assert served.control.control_plane == "codex_app_server"
    assert served.control.actions.send_input.state == "available"
    assert served.control.actions.terminate.reason == "not_granted"
    assert served.transcript.convergence == "current"
    assert served.host.state == "online"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "executing"
    assert served.presentation.access is not None
    assert served.presentation.access.key == "live_control"


def test_served_projector_describes_expired_activity_without_claiming_it_is_current():
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=82,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=1), kind="blocked"),
            _control(observed_at=NOW, grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW + timedelta(seconds=30),
    )

    assert served.activity.state == "unknown"
    assert served.activity.raw_kind == "blocked"
    assert served.activity.observed_at == NOW
    assert served.activity.valid_until == NOW + ACTIVITY_OBSERVATION_LEASE
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "no_recent_activity"
    assert served.presentation.primary.label == "Last observed blocked"
    assert served.presentation.primary.observed_at == NOW


def test_served_projector_holds_a_helm_tool_call_on_the_control_lease():
    """A tool call longer than the phase window is still running while the
    Helm control lease renews; it must not read "Last observed running"."""

    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=83,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=1)),
            _control(observed_at=NOW + timedelta(seconds=25), grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW + timedelta(seconds=30),
    )

    assert served.mode == "helm"
    assert served.control.connection == "connected"
    assert served.activity.state == "executing"
    assert served.activity.valid_until == served.control.valid_until
    assert served.presentation.primary is not None
    assert served.presentation.primary.label == "Running a command"


def test_served_projector_keeps_a_stale_helm_idle_observation_plain_idle():
    """The served (catalogd) path exercise of David's 2026-09 product decision:
    a managed Helm session's short activity lease (`ACTIVITY_OBSERVATION_LEASE`,
    15s) can expire long before the control lease does (`lease_ttl_ms`, 60s
    here). While the control lease is still fresh, an idle/needs_user
    observation must stay plain "Idle" rather than decay into "Last observed
    idle" the way `test_served_projector_describes_expired_activity_without_claiming_it_is_current`
    (raw kind `running`) still correctly does.
    """
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=83,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=1), kind="idle"),
            _control(observed_at=NOW, grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW + timedelta(seconds=30),
    )

    assert served.mode == "helm"
    assert served.activity.state == "unknown"
    assert served.activity.raw_kind == "idle"
    assert served.control.connection == "connected"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "idle"
    assert served.presentation.primary.label == "Idle"
    assert served.presentation.primary.tone == "idle"


def test_served_projector_holds_helm_delegation_on_control_lease_until_lease_expires():
    """Background subagents on a live Helm session often run longer than one
    30-minute registry report. While the Helm control lease renews and an agent
    in the registry is still seen working (its own tool hooks), active delegated
    work stays pending; when the lease expires or the registry is empty,
    delegation decays to unknown."""

    delegation_head = _head(
        family="delegation",
        source="claude_hook",
        source_epoch="run-1",
        value={
            "authority_class": "provider_runtime",
            "provider": "claude",
            "session_id": "session-1",
            "run_id": "run-1",
            "count": 2,
            "kinds": {"subagent": 1, "shell": 1},
            "items": [
                {
                    "id": "agent-1",
                    "kind": "subagent",
                    "status": "running",
                    "description": "Rebasing worktree and rerunning make validate",
                    "first_observed_at": NOW.isoformat(),
                    # Its last tool hook, two minutes before `later`.
                    "native_progress": {"status": "running", "observed_at": (NOW + timedelta(minutes=43)).isoformat()},
                },
                {
                    "id": "shell-1",
                    "kind": "shell",
                    "status": "running",
                    "description": "make dev",
                    "first_observed_at": NOW.isoformat(),
                },
            ],
            "source": "claude_hook",
            "observed_at": NOW.isoformat(),
            "valid_until": (NOW + timedelta(minutes=30)).isoformat(),
        },
    )
    later = NOW + timedelta(minutes=45)
    heads = [
        _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=15), kind="idle"),
        delegation_head,
        _control(observed_at=later - timedelta(seconds=10), grants=["interrupt", "send_input"]),
    ]

    shadow = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=84,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=heads,
        supported_operations={"send_input", "interrupt"},
        now=later,
    )
    assert shadow.delegation.state == "unknown"

    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=84,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=heads,
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=later),
        now=later,
    )
    assert served.mode == "helm"
    assert served.control.connection == "connected"
    assert served.delegation.state == "pending"
    assert served.delegation.count == 2
    assert served.delegation.kinds == {"subagent": 1, "shell": 1}
    assert served.delegation.valid_until == served.control.valid_until
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "delegated_work"
    assert served.presentation.signal.valid_until == served.control.valid_until

    # Once the Helm control lease itself expires, delegation decays to unknown.
    after_lease = later + timedelta(minutes=2)
    expired_served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=84,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=heads,
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=after_lease),
        now=after_lease,
    )
    assert expired_served.control.connection == "unknown"
    assert expired_served.delegation.state == "unknown"

    # An empty registry is not held past its natural horizon.
    empty_head = _head(
        family="delegation",
        source="claude_hook",
        source_epoch="run-1",
        value={
            "authority_class": "provider_runtime",
            "provider": "claude",
            "session_id": "session-1",
            "run_id": "run-1",
            "count": 0,
            "kinds": {},
            "items": [],
            "source": "claude_hook",
            "observed_at": NOW.isoformat(),
            "valid_until": (NOW + timedelta(minutes=30)).isoformat(),
        },
    )
    empty_served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=85,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=15), kind="idle"),
            empty_head,
            _control(observed_at=later - timedelta(seconds=10), grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=later),
        now=later,
    )
    assert empty_served.delegation.state == "unknown"


def _claude_registry_head(items: list[dict], *, observed_at: datetime) -> dict:
    return _head(
        family="delegation",
        source="claude_hook",
        source_epoch="run-1",
        value={
            "authority_class": "provider_runtime",
            "provider": "claude",
            "session_id": "session-1",
            "run_id": "run-1",
            "count": len(items),
            "kinds": {},
            "items": items,
            "source": "claude_hook",
            "observed_at": observed_at.isoformat(),
            "valid_until": (observed_at + timedelta(minutes=30)).isoformat(),
        },
    )


# The 2026-12-09 registry (session 235db108 on david010): the parent's own deploy
# poll, and a finished subagent's leftover `until grep ...` loop, which Claude
# keeps the subagent waiting on. The engine links the loop to its subagent.
_FINISHED_AGENT_LEFTOVER_ITEMS = [
    {
        "id": "bwhj8exnh",
        "kind": "shell",
        "status": "running",
        "description": "Poll the deploy",
        "first_observed_at": NOW.isoformat(),
    },
    {
        "id": "af72a2198e4c13cf7",
        "kind": "subagent",
        "status": "waiting",
        "description": "Tenant metrics token and deploy feed",
        "first_observed_at": NOW.isoformat(),
        "native_progress": {"status": "waiting", "observed_at": NOW.isoformat()},
    },
    {
        "id": "b2rtflt7z",
        "kind": "shell",
        "status": "running",
        "description": "Wait for the public health line",
        "parent_agent_id": "af72a2198e4c13cf7",
        "first_observed_at": NOW.isoformat(),
    },
]


def _served_claude_helm(
    items: list[dict],
    *,
    now: datetime,
    observed_at: datetime = NOW,
    control_at: datetime | None = None,
    activity: dict | None = None,
):
    return project_served_session_state_facts(
        session_id="session-1",
        commit_seq=86,
        catalog_facts=BOUND_CONTROL_CATALOG_FACTS,
        heads=[
            activity or _activity(observed_at=observed_at, valid_until=observed_at + timedelta(seconds=15), kind="idle"),
            _claude_registry_head(items, observed_at=observed_at),
            _control(observed_at=control_at or now - timedelta(seconds=10), grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=observed_at),
        host=SessionHostFacts(state="online", observed_at=now),
        now=now,
    )


def test_a_finished_agents_leftover_command_is_counted_once():
    served = _served_claude_helm(_FINISHED_AGENT_LEFTOVER_ITEMS, now=NOW + timedelta(minutes=5))

    assert served.delegation.state == "pending"
    # Counted once in the facts too, so a count beside the line agrees with it.
    assert served.delegation.count == 2
    assert served.delegation.kinds == {"shell": 2}
    assert served.delegation.summary == "2 commands running (1 left by a finished agent)"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "delegated_work"
    assert served.presentation.primary.label == "2 commands still running (1 left by a finished agent)"


def test_background_work_past_its_report_window_is_last_observed_not_running():
    """Nothing reports on a finished agent's leftover command, and a live Helm
    lease does not change that: past the report's window the server says what
    it last saw, and when, instead of "still running"."""

    later = NOW + timedelta(minutes=45)
    served = _served_claude_helm(_FINISHED_AGENT_LEFTOVER_ITEMS, now=later)

    assert served.control.connection == "connected"
    assert served.delegation.state == "unknown"
    assert served.delegation.observed_at == NOW
    assert served.delegation.valid_until == NOW + timedelta(minutes=30)
    assert [item.id for item in served.delegation.items or []] == ["bwhj8exnh", "af72a2198e4c13cf7", "b2rtflt7z"]
    assert served.delegation.summary == "Last observed: 2 commands running (1 left by a finished agent)"
    primary = served.presentation.primary
    assert primary is not None
    assert primary.key == "no_recent_activity"
    assert primary.label == "Last observed: 2 commands running (1 left by a finished agent)"
    assert primary.observed_at == NOW
    assert "still running" not in primary.label
    assert served.presentation.signal.state == "unknown"


def test_last_observed_background_work_survives_a_lapsed_lease():
    """A Mac that slept (or a Shadow session, which has no lease) leaves the
    last report standing as last observed, not as nothing."""

    later = NOW + timedelta(minutes=45)
    served = _served_claude_helm(_FINISHED_AGENT_LEFTOVER_ITEMS, now=later, control_at=NOW)

    assert served.control.connection != "connected"
    assert served.delegation.state == "unknown"
    assert served.delegation.count == 2
    assert served.delegation.summary == "Last observed: 2 commands running (1 left by a finished agent)"
    assert served.presentation.primary is not None
    assert served.presentation.primary.label == "Last observed: 2 commands running (1 left by a finished agent)"


@pytest.mark.parametrize(
    ("status", "progress_status"),
    [("completed", "running"), ("failed", "running"), ("running", "waiting"), ("running", "completed")],
)
def test_an_agent_that_stopped_working_does_not_hold_a_stale_registry(status, progress_status):
    later = NOW + timedelta(minutes=45)
    items = [
        {
            "id": "agent-1",
            "kind": "subagent",
            "status": status,
            "first_observed_at": NOW.isoformat(),
            "native_progress": {"status": progress_status, "observed_at": (later - timedelta(minutes=2)).isoformat()},
        },
        {"id": "shell-1", "kind": "shell", "status": "running", "first_observed_at": NOW.isoformat()},
    ]

    served = _served_claude_helm(items, now=later)

    assert served.control.connection == "connected"
    assert served.delegation.state == "unknown"


def test_a_fresh_idle_outranks_an_older_background_report():
    later = NOW + timedelta(minutes=45)
    served = _served_claude_helm(
        _FINISHED_AGENT_LEFTOVER_ITEMS,
        now=later,
        activity=_activity(observed_at=later - timedelta(seconds=2), valid_until=later + timedelta(seconds=13), kind="idle"),
    )

    assert served.activity.state == "quiescent"
    assert served.delegation.state == "unknown"
    assert served.presentation.primary is not None
    assert served.presentation.primary.label == "Idle"


def test_served_projector_without_control_head_fails_actions_closed():
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=82,
        catalog_facts={
            **CATALOG_FACTS,
            "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
            "connections": [
                {
                    "run_id": "run-1",
                    "control_plane": "codex_app_server",
                    "state": "detached",
                    "can_resume": True,
                    "released_at": None,
                }
            ],
        },
        heads=[],
        supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="unknown"),
        host=SessionHostFacts(state="unknown"),
        now=NOW,
    )

    assert served.mode == "helm"
    assert served.control.ownership == "owned"
    assert served.control.connection == "unknown"
    assert served.control.actions.send_input.reason == "control_unknown"
    assert served.control.actions.interrupt.reason == "control_unknown"
    assert served.control.actions.terminate.reason == "control_unknown"
    assert served.control.actions.reattach.state == "available"
    assert served.control.actions.resume.state == "unavailable"
    assert served.control.actions.resume.reason == "machine_unknown"


def test_served_console_keeps_live_control_and_fifo_send_without_interrupt_support():
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=83,
        catalog_facts={
            "catalog": {
                "provider": "codex",
                "cwd": "/repo",
                "started_at": (NOW - timedelta(minutes=1)).isoformat(),
                "origin_kind": "console",
                "launch_surface": "ios",
            },
            "primary_thread": {"device_id": "cinder", "cwd": "/repo"},
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(seconds=5)).isoformat(),
                "ended_at": None,
            },
            "connections": [],
            "console_control": {
                "turn_state": "active",
                "machine_online": True,
                "adapter_available": True,
                "interrupt_adapter_available": False,
                "can_start_turn": True,
                "start_turn_blocked_by": None,
                "can_interrupt_active_turn": False,
            },
        },
        heads=[_activity(observed_at=NOW, valid_until=NOW + timedelta(minutes=1))],
        supported_operations=set(),
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.mode == "console"
    assert served.control.ownership == "owned"
    assert served.control.connection == "connected"
    assert served.control.actions.start_turn.state == "available"
    assert served.control.actions.interrupt.state == "unavailable"
    assert served.control.actions.interrupt.reason == "unsupported"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "executing"
    assert served.presentation.access is not None
    assert served.presentation.access.key == "live_control"


def test_served_projector_refuses_resume_for_a_current_running_owner():
    continuation = _head(
        family="continuation",
        value=_resume_continuation(),
        source="managed_resume_contract_scan",
    )
    served = _resume_projection(
        heads=[_control(observed_at=NOW), continuation],
    )

    assert served.run is not None and served.run.lifecycle == "running"
    assert served.control is not None
    assert served.control.actions.resume.state == "unavailable"
    assert served.control.actions.resume.reason == "run_active"


def test_served_projector_refuses_resume_for_a_pending_starting_owner():
    continuation = _head(
        family="continuation",
        value=_resume_continuation(),
        source="managed_resume_contract_scan",
    )
    served = _resume_projection(starting=True, heads=[continuation])

    assert served.run is not None and served.run.lifecycle == "starting"
    assert served.control is not None
    assert served.control.actions.resume.state == "unavailable"
    assert served.control.actions.resume.reason == "run_active"


def test_served_projector_prepares_resume_for_expired_run_evidence():
    expired_at = NOW - timedelta(hours=3)
    continuation = _head(
        family="continuation",
        value=_resume_continuation(observed_at=expired_at),
        source="managed_resume_contract_scan",
    )
    served = _resume_projection(
        heads=[
            _control(observed_at=NOW - timedelta(minutes=5)),
            continuation,
        ],
    )

    # Expiry does not manufacture an ended run, but it also does not claim
    # that an owner is live.  The local resume.v2 admission gets the final
    # atomic owner decision after this command-preparation gate.
    assert served.run is not None and served.run.lifecycle == "unknown"
    assert served.control is not None
    assert served.control.actions.resume.state == "available"


def test_served_projector_keeps_unknown_run_resume_closed_without_machine_admission():
    continuation = _head(
        family="continuation",
        value=_resume_continuation(),
        source="managed_resume_contract_scan",
    )

    for host_state, reason in (("offline", "machine_offline"), ("unknown", "machine_unknown")):
        served = _resume_projection(host_state=host_state, heads=[continuation])
        assert served.run is not None and served.run.lifecycle == "unknown"
        assert served.control is not None
        assert served.control.actions.resume.state == "unavailable"
        assert served.control.actions.resume.reason == reason


def test_served_projector_reports_retained_contract_and_native_owner_failures():
    missing = _resume_projection(heads=[])
    assert missing.control is not None
    assert missing.control.actions.resume.reason == "contract_missing"

    owner_alive = _head(
        family="continuation",
        value=_resume_continuation(
            contract_state="invalid",
            unavailable_reason="execution_owner_alive",
        ),
        source="managed_resume_contract_scan",
    )
    refused = _resume_projection(heads=[owner_alive])
    assert refused.control is not None
    assert refused.control.actions.resume.reason == "execution_owner_alive"


def test_served_projector_offers_cold_resume_only_from_matching_machine_contract():
    continuation = {
        "authority_class": "retained_launch_contract",
        "provider": "codex",
        "session_id": "session-1",
        "provider_session_id": "provider-thread-1",
        "cwd": "/repo",
        "contract_state": "valid",
        "unavailable_reason": None,
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/codex/session-1.json",
        "observed_at": NOW.isoformat(),
        "valid_until": (NOW + timedelta(minutes=20)).isoformat(),
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=83,
        catalog_facts={
            "catalog": {
                "provider": "codex",
                "cwd": "/repo",
                "started_at": (NOW - timedelta(hours=1)).isoformat(),
                "origin_kind": None,
                "launch_surface": "terminal",
            },
            "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(minutes=10)).isoformat(),
                "ended_at": (NOW - timedelta(minutes=1)).isoformat(),
                "exit_status": "user_closed",
            },
            "connections": [],
            "resume": {"provider_session_id": "provider-thread-1"},
        },
        heads=[_head(family="continuation", value=continuation, source="managed_resume_contract_scan")],
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.mode == "helm"
    assert served.run is not None and served.run.lifecycle == "ended"
    assert served.control is not None
    assert served.control.actions.resume.state == "available"
    # An ended Helm run has no access left to describe. Reading the lease ladder
    # here reported "Control unknown" on every finished session.
    assert served.presentation.access is None
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "ended"


def test_served_projector_keeps_resume_when_the_contract_observation_expired():
    """An expired contract observation is not a missing contract.

    The observation carries a 20-minute `valid_until` and the machine cannot
    refresh every contract in one heartbeat, so dropping the expired head made
    Resume answer `contract_missing` for sessions whose contract, workspace and
    rollout were all still on disk.
    """

    continuation = {
        "authority_class": "retained_launch_contract",
        "provider": "codex",
        "session_id": "session-1",
        "provider_session_id": "provider-thread-1",
        "cwd": "/repo",
        "contract_state": "valid",
        "unavailable_reason": None,
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/codex/session-1.json",
        "observed_at": (NOW - timedelta(hours=3)).isoformat(),
        "valid_until": (NOW - timedelta(hours=3) + timedelta(minutes=20)).isoformat(),
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=84,
        catalog_facts={
            "catalog": {
                "provider": "codex",
                "cwd": "/repo",
                "started_at": (NOW - timedelta(days=2)).isoformat(),
                "origin_kind": None,
                "launch_surface": "terminal",
            },
            "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(days=2)).isoformat(),
                "ended_at": (NOW - timedelta(days=1)).isoformat(),
                "exit_status": "user_closed",
            },
            "connections": [],
            "resume": {"provider_session_id": "provider-thread-1"},
        },
        heads=[_head(family="continuation", value=continuation, source="managed_resume_contract_scan")],
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.control is not None
    assert served.control.actions.resume.state == "available"
    assert served.presentation.access is None


def test_served_projector_stops_offering_resume_once_the_contract_observation_is_ancient():
    """Deleting a contract is silent, so absence has to become meaningful.

    The scanner emits observations for files that exist and nothing at all for
    one that is gone. Retaining the last observation forever would keep offering
    Resume on a contract the machine removed, so retention is bounded.
    """

    observed_at = NOW - CONTINUATION_RETENTION - timedelta(minutes=1)
    continuation = {
        "authority_class": "retained_launch_contract",
        "provider": "codex",
        "session_id": "session-1",
        "provider_session_id": "provider-thread-1",
        "cwd": "/repo",
        "contract_state": "valid",
        "unavailable_reason": None,
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/codex/session-1.json",
        "observed_at": observed_at.isoformat(),
        "valid_until": (observed_at + timedelta(minutes=20)).isoformat(),
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=86,
        catalog_facts={
            "catalog": {
                "provider": "codex",
                "cwd": "/repo",
                "started_at": (NOW - timedelta(days=3)).isoformat(),
                "origin_kind": None,
                "launch_surface": "terminal",
            },
            "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(days=3)).isoformat(),
                "ended_at": (NOW - timedelta(days=3)).isoformat(),
                "exit_status": "user_closed",
            },
            "connections": [],
            "resume": {"provider_session_id": "provider-thread-1"},
        },
        heads=[_head(family="continuation", value=continuation, source="managed_resume_contract_scan")],
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.control is not None
    assert served.control.actions.resume.state == "unavailable"
    assert served.control.actions.resume.reason == "contract_missing"


def test_served_projector_still_refuses_resume_when_the_contract_is_invalid():
    continuation = {
        "authority_class": "retained_launch_contract",
        "provider": "codex",
        "session_id": "session-1",
        "provider_session_id": None,
        "cwd": None,
        "contract_state": "invalid",
        "unavailable_reason": "provider_state_missing",
        "source": "managed_resume_contract_scan",
        "raw_locator": "/state/contracts/codex/session-1.json",
        "observed_at": (NOW - timedelta(hours=3)).isoformat(),
        "valid_until": (NOW - timedelta(hours=3) + timedelta(minutes=20)).isoformat(),
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=85,
        catalog_facts={
            "catalog": {
                "provider": "codex",
                "cwd": "/repo",
                "started_at": (NOW - timedelta(days=2)).isoformat(),
                "origin_kind": None,
                "launch_surface": "terminal",
            },
            "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(days=2)).isoformat(),
                "ended_at": (NOW - timedelta(days=1)).isoformat(),
                "exit_status": "user_closed",
            },
            "connections": [],
            "resume": {"provider_session_id": "provider-thread-1"},
        },
        heads=[_head(family="continuation", value=continuation, source="managed_resume_contract_scan")],
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.control is not None
    assert served.control.actions.resume.state == "unavailable"
    assert served.control.actions.resume.reason == "provider_state_missing"


def test_exact_control_authorization_rejects_expiry_divergence_and_tampering():
    head = _control(observed_at=NOW, grants=["send_input"])
    allowed = authorize_exact_control_fact(
        session_id="session-1",
        run_id="run-1",
        provider="codex",
        connection_id="connection-1",
        lease_generation="lease-1",
        operation="send_input",
        heads=[head],
        supported_operations={"send_input"},
        now=NOW,
    )
    assert allowed.allowed is True

    expired = authorize_exact_control_fact(
        session_id="session-1",
        run_id="run-1",
        provider="codex",
        connection_id="connection-1",
        lease_generation="lease-1",
        operation="send_input",
        heads=[head],
        supported_operations={"send_input"},
        now=NOW + timedelta(minutes=2),
    )
    assert expired.allowed is False
    assert expired.reason == "lease_expired"

    diverged = authorize_exact_control_fact(
        session_id="session-1",
        run_id="different-run",
        provider="codex",
        connection_id="connection-1",
        lease_generation="lease-1",
        operation="send_input",
        heads=[head],
        supported_operations={"send_input"},
        now=NOW,
    )
    assert diverged.allowed is False
    assert diverged.reason == "identity_diverged"

    tampered = {**head, "evidence_hash": "0" * 64}
    rejected = authorize_exact_control_fact(
        session_id="session-1",
        run_id="run-1",
        provider="codex",
        connection_id="connection-1",
        lease_generation="lease-1",
        operation="send_input",
        heads=[tampered],
        supported_operations={"send_input"},
        now=NOW,
    )
    assert rejected.allowed is False
    assert rejected.reason == "control_head_rejected"


def test_control_head_renewed_by_durable_connection_last_health_at_prevents_false_reattach():
    """When the machine's control lease heartbeat (`connections.last_health_at`)
    is newer than the reducer head's `observed_at`, the bound control head stays
    valid and does not flip an active Helm session to Reattach."""
    catalog_facts = {
        **BOUND_CONTROL_CATALOG_FACTS,
        "connections": [
            {
                **BOUND_CONTROL_CATALOG_FACTS["connections"][0],
                "can_resume": True,
                "last_health_at": (NOW + timedelta(minutes=14)).isoformat(),
            }
        ],
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=90,
        catalog_facts=catalog_facts,
        heads=[
            _activity(observed_at=NOW + timedelta(minutes=14, seconds=50), valid_until=NOW + timedelta(minutes=15, seconds=5)),
            _control(observed_at=NOW, grants=["interrupt", "send_input"]),
        ],
        supported_operations={"send_input", "interrupt", "reattach", "resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW + timedelta(minutes=14)),
        host=SessionHostFacts(state="online", observed_at=NOW + timedelta(minutes=14)),
        now=NOW + timedelta(minutes=14, seconds=55),
    )

    assert served.control.connection == "connected"
    assert served.control.actions.send_input.state == "available"
    assert served.control.actions.reattach.state == "unavailable"
    assert served.control.actions.reattach.reason == "already_connected"


def test_served_projector_without_control_head_blocks_reattach_when_run_active_or_attached():
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=91,
        catalog_facts={
            **BOUND_CONTROL_CATALOG_FACTS,
            "connections": [
                {
                    **BOUND_CONTROL_CATALOG_FACTS["connections"][0],
                    "state": "attached",
                    "can_resume": True,
                }
            ],
        },
        heads=[],
        supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="unknown"),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.control.actions.reattach.state == "unavailable"
    assert served.control.actions.reattach.reason == "already_connected"


def test_ended_helm_run_projects_runtime_terminal_reason_without_closing_session():
    """Exiting a Helm cleanly (`terminal_state=session_ended`, `terminal_reason=user_closed`)
    exposes `user_closed` on `run.end_reason` while keeping durable session disposition open."""
    ended_at = NOW - timedelta(minutes=1)
    catalog_facts = {
        **CATALOG_FACTS,
        "readiness": {"state": "adopted", "execution_lifetime": "live_control"},
        "latest_run": {
            "id": "run-1",
            "started_at": (NOW - timedelta(minutes=20)).isoformat(),
            "ended_at": ended_at.isoformat(),
            "exit_status": "exit_0",
        },
        "runtime": {
            "run_id": "run-1",
            "terminal_state": "session_ended",
            "terminal_reason": "user_closed",
        },
    }
    served = project_served_session_state_facts(
        session_id="session-1",
        commit_seq=92,
        catalog_facts=catalog_facts,
        heads=[],
        supported_operations={"resume"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=ended_at),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.disposition.state == "open"
    assert served.disposition.close_reason is None
    assert served.run is not None
    assert served.run.lifecycle == "ended"
    assert served.run.end_reason == "user_closed"


def test_ended_helm_run_preserves_remote_terminate_and_signal_reasons_and_ignores_stale_runtime_run():
    ended_at = NOW - timedelta(minutes=1)
    remote = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=93,
        catalog_facts={
            **CATALOG_FACTS,
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(minutes=10)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "exit_143",
            },
            "runtime": {
                "run_id": "run-1",
                "terminal_state": "session_ended",
                "terminal_reason": "remote_terminate",
            },
        },
        heads=[],
        now=NOW,
    )
    assert remote.run is not None
    assert remote.run.end_reason == "remote_terminate"

    signalled = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=94,
        catalog_facts={
            **CATALOG_FACTS,
            "latest_run": {
                "id": "run-1",
                "started_at": (NOW - timedelta(minutes=10)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "exit_137",
            },
            "runtime": {
                "run_id": "run-1",
                "terminal_state": "process_gone",
                "terminal_reason": "provider_signal",
            },
        },
        heads=[],
        now=NOW,
    )
    assert signalled.run is not None
    # SIGKILL (137): nobody asked the provider to stop, so it crashed.
    assert signalled.run.end_reason == "provider_crashed"

    mismatched_runtime = project_shadow_session_state_facts(
        session_id="session-1",
        commit_seq=95,
        catalog_facts={
            **CATALOG_FACTS,
            "latest_run": {
                "id": "run-2",
                "started_at": (NOW - timedelta(minutes=10)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "exit_1",
            },
            "runtime": {
                "run_id": "run-1",
                "terminal_state": "session_ended",
                "terminal_reason": "user_closed",
            },
        },
        heads=[],
        now=NOW,
    )
    assert mismatched_runtime.run is not None
    assert mismatched_runtime.run.end_reason == "exit_1"


def test_a_terminal_provider_that_died_on_its_own_is_a_crash_and_a_deliberate_stop_is_not():
    ended_at = NOW - timedelta(minutes=1)

    def end(exit_status: str, terminal_state: str, terminal_reason: str):
        served = project_shadow_session_state_facts(
            session_id="session-1",
            commit_seq=97,
            catalog_facts={
                **CATALOG_FACTS,
                "latest_run": {
                    "id": "run-1",
                    "started_at": (NOW - timedelta(minutes=10)).isoformat(),
                    "ended_at": ended_at.isoformat(),
                    "exit_status": exit_status,
                },
                "runtime": {"run_id": "run-1", "terminal_state": terminal_state, "terminal_reason": terminal_reason},
            },
            heads=[],
            now=NOW,
        )
        assert served.run is not None
        return served.run.end_reason

    assert end("exit_139", "process_gone", "provider_signal") == "provider_crashed"  # segfault
    assert end("exit_1", "process_gone", "provider_exit") == "provider_crashed"
    assert end("exit_143", "process_gone", "provider_signal") == "provider_signal"  # asked to stop
    assert end("exit_130", "process_gone", "provider_signal") == "provider_signal"  # Ctrl-C
    assert end("exit_129", "process_gone", "provider_signal") == "provider_signal"  # terminal closed
    assert end("exit_137", "session_ended", "remote_terminate") == "remote_terminate"  # Longhouse stopped it
    assert end("exit_0", "session_ended", "user_closed") == "user_closed"


def test_completed_console_run_stays_idle_with_runtime_terminal_reason():
    ended_at = NOW - timedelta(seconds=30)
    served = project_served_session_state_facts(
        session_id="session-console",
        commit_seq=96,
        catalog_facts={
            **CATALOG_FACTS,
            "catalog": {
                **CATALOG_FACTS["catalog"],
                "origin_kind": "console",
                "launch_surface": "web",
            },
            "readiness": {"state": "adopted", "execution_lifetime": "one_shot"},
            "latest_run": {
                "id": "run-c1",
                "started_at": (NOW - timedelta(minutes=2)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "exit_0",
            },
            "runtime": {
                "run_id": "run-c1",
                "terminal_state": "run_completed",
                "terminal_reason": "turn_completed",
            },
        },
        heads=[],
        supported_operations={"start_turn"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=ended_at),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.run is not None
    assert served.run.end_reason == "exit_0"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "idle"


def test_failed_console_run_without_a_reason_heads_with_the_provider_failure_its_words_name():
    """An Antigravity Console turn agy ended on a rejected key: the adapter reports `run_failed` with agy's words,
    the terminal classifies them into the run's exit status, and the headline names the failure."""

    ended_at = NOW - timedelta(seconds=30)
    served = project_served_session_state_facts(
        session_id="session-console",
        commit_seq=97,
        catalog_facts={
            **CATALOG_FACTS,
            "catalog": {**CATALOG_FACTS["catalog"], "origin_kind": "console", "launch_surface": "web"},
            "readiness": {"state": "adopted", "execution_lifetime": "one_shot"},
            "latest_run": {
                "id": "run-c2",
                "started_at": (NOW - timedelta(minutes=2)).isoformat(),
                "ended_at": ended_at.isoformat(),
                "exit_status": "provider_auth_invalid",
            },
            "runtime": {"run_id": "run-c2", "terminal_state": "run_failed", "terminal_reason": "run_failed"},
        },
        heads=[],
        supported_operations={"start_turn"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current", last_append_at=ended_at),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )

    assert served.run is not None
    assert served.run.end_reason == "provider_auth_invalid"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "provider_auth_required"
    assert served.presentation.primary.tone == "blocked"


def _background_fact(kind: str, at: datetime, position: int, payload: dict) -> dict:
    return {"kind": kind, "at": at.isoformat(), "source_position": position, "payload": payload}


def test_served_projector_lists_antigravity_background_tasks_the_transcript_shows_running():
    """Antigravity's hooks report no task registry: its turn ends while a
    background command it started keeps running. The transcript's task starts
    and ends say what is still running."""

    started = NOW - timedelta(minutes=20)
    provider_facts = [
        # Dropped with every other task when the runtime restarted.
        _background_fact(
            "delegation.background",
            started - timedelta(minutes=30),
            10,
            {"task_id": "c/task-3", "tool_name": "run_command", "summary": "Tail the old log", "status": "running"},
        ),
        _background_fact(
            "delegation.task_notification",
            started - timedelta(minutes=25),
            20,
            {"task_id": "*", "status": "stopped", "source": "antigravity_task_notice"},
        ),
        # Finished.
        _background_fact(
            "delegation.background",
            started - timedelta(minutes=5),
            30,
            {"task_id": "c/task-7", "tool_name": "run_command", "summary": "Run the unit tests", "status": "running"},
        ),
        _background_fact(
            "delegation.task_notification",
            started - timedelta(minutes=1),
            40,
            {"task_id": "c/task-7", "status": "completed", "source": "antigravity_task_notice"},
        ),
        # Still running.
        _background_fact(
            "delegation.background",
            started,
            50,
            {"task_id": "c/task-9", "tool_name": "run_command", "summary": "Balance the root filesystem", "status": "running"},
        ),
    ]
    catalog_facts = {**BOUND_CONTROL_CATALOG_FACTS, "provider_facts": provider_facts}
    heads = [
        _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=15), kind="idle"),
        _control(observed_at=NOW - timedelta(seconds=10), grants=["interrupt", "send_input"]),
    ]

    def served(facts: dict, served_heads: list[dict]):
        return project_served_session_state_facts(
            session_id="session-1",
            commit_seq=84,
            catalog_facts=facts,
            heads=served_heads,
            supported_operations={"send_input", "interrupt"},
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
            host=SessionHostFacts(state="online", observed_at=NOW),
            now=NOW,
        )

    state = served(catalog_facts, heads)
    assert state.control.connection == "connected"
    assert state.delegation.state == "pending"
    assert state.delegation.source == "transcript"
    assert state.delegation.kinds == {"shell": 1}
    assert [(item.id, item.kind, item.description, item.started_at) for item in state.delegation.items or []] == [
        ("c/task-9", "shell", "Balance the root filesystem", started)
    ]
    assert state.presentation.primary is not None
    assert state.presentation.primary.key == "delegated_work"

    # Once the task's end arrives, nothing is running.
    ended = [
        *provider_facts,
        _background_fact(
            "delegation.task_notification",
            NOW - timedelta(seconds=30),
            60,
            {"task_id": "c/task-9", "status": "completed", "source": "antigravity_task_notice"},
        ),
    ]
    assert served({**catalog_facts, "provider_facts": ended}, heads).delegation.items is None

    # A live registry speaks for itself, even when it is empty.
    registry = _head(
        family="delegation",
        source="antigravity_acp",
        source_epoch="run-1",
        value={
            "authority_class": "provider_runtime",
            "provider": "antigravity",
            "session_id": "session-1",
            "run_id": "run-1",
            "count": 0,
            "items": [],
            "source": "antigravity_acp",
            "observed_at": NOW.isoformat(),
            "valid_until": (NOW + timedelta(minutes=5)).isoformat(),
        },
    )
    assert served(catalog_facts, [*heads, registry]).delegation.items == []


def test_served_projector_names_antigravity_background_tasks_by_what_they_run():
    """A background command is a shell and a spawned agent a subagent. A timer
    is waiting, not working, and the session's schedules already list it, so it
    is not background work; anything else is a plain task."""

    def served(provider_facts: list[dict]):
        return project_served_session_state_facts(
            session_id="session-1",
            commit_seq=84,
            catalog_facts={**BOUND_CONTROL_CATALOG_FACTS, "provider_facts": provider_facts},
            heads=[
                _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=15), kind="idle"),
                _control(observed_at=NOW - timedelta(seconds=10), grants=["interrupt", "send_input"]),
            ],
            supported_operations={"send_input", "interrupt"},
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
            host=SessionHostFacts(state="online", observed_at=NOW),
            now=NOW,
        )

    def start(task_id: str, tool_name: str, at: datetime, position: int) -> dict:
        payload = {"task_id": task_id, "tool_name": tool_name, "summary": f"{tool_name} task", "status": "running"}
        return _background_fact("delegation.background", at, position, payload)

    timer = start("c/task-1", "schedule", NOW - timedelta(minutes=9), 10)
    state = served([timer])
    assert state.delegation.items is None
    assert state.presentation.primary is None or state.presentation.primary.key != "delegated_work"

    state = served(
        [
            timer,
            start("c/task-2", "invoke_subagent", NOW - timedelta(minutes=8), 20),
            start("c/task-3", "open_browser", NOW - timedelta(minutes=7), 30),
        ]
    )
    assert [(item.id, item.kind) for item in state.delegation.items or []] == [
        ("c/task-2", "subagent"),
        ("c/task-3", "other"),
    ]
    assert state.delegation.kinds == {"subagent": 1, "other": 1}

    # A plain task alone leaves an idle session quiet.
    state = served([start("c/task-3", "open_browser", NOW - timedelta(minutes=7), 30)])
    assert state.presentation.primary is not None
    assert state.presentation.primary.label == "1 task still running"
    assert state.presentation.signal.state != "working"


def test_served_projector_does_not_trust_a_task_start_older_than_a_full_notice_window():
    """A session read carries only the newest task notices. When that window is
    full, a task that started before its oldest notice may have ended in a
    notice the read left out, so it is not listed as running."""

    from zerg.services.background_tasks import TASK_NOTICE_READ_LIMIT

    old_start = _background_fact(
        "delegation.background",
        NOW - timedelta(hours=2),
        1,
        {"task_id": "c/task-1", "tool_name": "run_command", "summary": "Run the long job", "status": "running"},
    )

    def notices(count: int) -> list[dict]:
        return [
            _background_fact(
                "delegation.task_notification",
                NOW - timedelta(minutes=90) + timedelta(seconds=index),
                100 + index,
                {"task_id": f"c/task-{100 + index}", "status": "completed", "source": "antigravity_task_status"},
            )
            for index in range(count)
        ]

    def served(provider_facts: list[dict]):
        return project_served_session_state_facts(
            session_id="session-1",
            commit_seq=84,
            catalog_facts={**BOUND_CONTROL_CATALOG_FACTS, "provider_facts": provider_facts},
            heads=[
                _activity(observed_at=NOW, valid_until=NOW + timedelta(seconds=15), kind="idle"),
                _control(observed_at=NOW - timedelta(seconds=10), grants=["interrupt", "send_input"]),
            ],
            supported_operations={"send_input", "interrupt"},
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="current", last_append_at=NOW),
            host=SessionHostFacts(state="online", observed_at=NOW),
            now=NOW,
        )

    assert [item.id for item in served([old_start, *notices(TASK_NOTICE_READ_LIMIT - 1)]).delegation.items or []] == ["c/task-1"]
    assert served([old_start, *notices(TASK_NOTICE_READ_LIMIT)]).delegation.items is None


def test_background_task_order_compares_times_not_strings():
    """``Z`` and ``+00:00`` times, with and without fractions, order by time."""

    from zerg.services.background_tasks import BackgroundTasks

    facts = [
        # Newest first: the restart notice comes a fraction of a second after the start.
        {"kind": "delegation.task_notification", "at": "2026-12-01T19:00:00.123456Z", "payload": {"task_id": "*", "status": "cancelled"}},
        {"kind": "delegation.background", "at": "2026-12-01T19:00:00Z", "payload": {"task_id": "c/task-1", "status": "running"}},
    ]
    assert BackgroundTasks.from_facts(facts).open_tasks() == []


def _console_activity(*, run_id: str, observed_at: datetime, kind: str) -> dict:
    head = _head(
        family="activity",
        source="claude_print",
        source_epoch=run_id,
        value={
            "authority_class": "provider_runtime",
            "provider": "claude",
            "session_id": "session-console",
            "run_id": run_id,
            "kind": kind,
            "raw_kind": kind,
            "source": "claude_print",
            "observed_at": observed_at.isoformat(),
            "valid_until": (observed_at + timedelta(minutes=10)).isoformat(),
        },
    )
    return head


def _console_wake_gap_facts(*, ended_at: datetime, runtime_asserted_at: datetime | None = None) -> dict:
    return {
        **CATALOG_FACTS,
        "catalog": {**CATALOG_FACTS["catalog"], "session_id": "session-console", "origin_kind": "console", "launch_surface": "web"},
        "readiness": {"state": "adopted", "execution_lifetime": "one_shot"},
        "latest_run": {
            "id": "run-wake-2",
            "started_at": (ended_at - timedelta(minutes=3)).isoformat(),
            "ended_at": ended_at.isoformat(),
            "exit_status": "run_completed",
        },
        "runtime": {
            "run_id": "run-wake-2",
            "terminal_state": "run_completed",
            "terminal_reason": "run_completed",
            "last_asserted_at": runtime_asserted_at.isoformat() if runtime_asserted_at is not None else None,
        },
    }


def _project_console(heads: list[dict], catalog_facts: dict):
    return project_served_session_state_facts(
        session_id="session-console",
        commit_seq=97,
        catalog_facts=catalog_facts,
        heads=heads,
        supported_operations={"start_turn"},
        pending_interaction=None,
        transcript=SessionTranscriptFacts(convergence="current"),
        host=SessionHostFacts(state="online", observed_at=NOW),
        now=NOW,
    )


def test_console_activity_survives_the_gap_between_wake_runs():
    """One `claude --print` process spans many runs: each background-task wake
    opens a new one. Between two wakes the latest run has ended while the
    process lives, and its last observation is still the truth about the main
    loop. It used to be rejected outright, leaving the row with no evidence and
    a recency anchor from whatever durable column happened to be stale."""

    ended_at = NOW - timedelta(seconds=5)
    heads = [
        _console_activity(run_id="run-wake-1", observed_at=NOW - timedelta(minutes=9), kind="running"),
        _console_activity(run_id="run-wake-2", observed_at=ended_at, kind="idle"),
    ]
    served = _project_console(heads, _console_wake_gap_facts(ended_at=ended_at))

    assert served.run is not None and served.run.lifecycle == "ended"
    # Bound to the latest run: the older run's evidence still never competes.
    assert served.activity.raw_kind == "idle"
    assert served.activity.observed_at == ended_at
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "idle"


def test_console_ended_run_evidence_is_not_renewed_by_a_machine_assertion():
    """A machine assertion vouches for an open run. After the run ended, it
    must not hold the run's last `running` observation current."""

    observed_at = NOW - timedelta(minutes=2)
    heads = [_console_activity(run_id="run-wake-2", observed_at=observed_at, kind="running")]
    served = _project_console(heads, _console_wake_gap_facts(ended_at=NOW - timedelta(seconds=30), runtime_asserted_at=NOW))

    assert served.activity.state == "unknown"
    assert served.activity.raw_kind == "running"
    assert served.presentation.primary is not None
    assert served.presentation.primary.key == "idle"


def test_active_console_wake_advances_turn_started_at_past_previous_turn():
    """A Console background-task wake is a provider notification, so sealed
    turn_state keeps the previous human turn's timestamp. While the wake turn is
    active, turn.started_at advances to the active Console turn's created_at."""
    from zerg.services.session_state_facts_projector import project_turn_facts

    old_turn_us = int((NOW - timedelta(hours=2)).timestamp() * 1_000_000)
    wake_started_at = NOW - timedelta(seconds=12)
    turn = project_turn_facts(
        {"turn_at_us": old_turn_us, "open": []},
        activity_state="thinking",
        latest_run={"id": "run-wake-3", "started_at": wake_started_at.isoformat(), "ended_at": None},
        latest_console_turn={"state": "active", "origin": "wake", "created_at": wake_started_at.isoformat()},
    )
    assert turn.started_at == wake_started_at

    # Once the turn is settled/idle, the historical sealed turn_at_us stands.
    idle_turn = project_turn_facts(
        {"turn_at_us": old_turn_us, "open": []},
        activity_state="quiescent",
        latest_run={"id": "run-wake-3", "started_at": wake_started_at.isoformat(), "ended_at": NOW.isoformat()},
        latest_console_turn={"state": "completed", "origin": "wake", "created_at": wake_started_at.isoformat()},
    )
    assert idle_turn.started_at == NOW - timedelta(hours=2)
