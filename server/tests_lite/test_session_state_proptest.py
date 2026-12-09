"""Stateful Hypothesis property tests for session-state projection and catalogd run ownership.

Two bounded RuleBasedStateMachines exercise the real reducer, projector, and
CatalogStore SQLite transactions without leaving `.hypothesis/` cache artifacts:

1. `SessionStateProjectorMachine`: drives interleaved activity observations,
   tool starts/ends, control heartbeats, status assertions, structured
   interactions, clock jumps across freshness/ownership horizons, duplicate,
   out-of-order, and conflicting observations, host/transcript changes, and
   run/session lifecycle transitions through `reduce_fact_batch` +
   `project_served_session_state_facts` + `authorize_exact_control_fact`.
2. `CatalogdRunOwnershipMachine`: drives Helm launches, Helm resumes, Console
   turns (including idempotent replays and conflicts), turn settlements,
   runtime signals, machine heartbeats (including absence snapshots and exact
   process exit), and stale-owner timeouts against a real isolated SQLite
   `CatalogStore`.
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import tempfile
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

import yaml
from hypothesis import settings
from hypothesis import strategies as st
from hypothesis.stateful import RuleBasedStateMachine
from hypothesis.stateful import initialize
from hypothesis.stateful import invariant
from hypothesis.stateful import precondition
from hypothesis.stateful import rule
from sqlalchemy.orm import Session

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import _validate_heartbeat_stamp
from zerg.catalogd.server import _validate_managed_lease
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.state_writer import read_typed_session_heads
from zerg.catalogd.store import CatalogStore
from zerg.machine_evidence import RUN_EXIT_AUTHORITY
from zerg.machine_evidence import canonical_evidence_hash
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionConnection
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveUser
from zerg.services.live_control_catalog import live_control_command_block_reason
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_state_contract import SessionHostFacts
from zerg.services.session_state_contract import SessionPendingInteractionFacts
from zerg.services.session_state_contract import SessionTranscriptFacts
from zerg.services.session_state_contract import helm_idle_persists
from zerg.services.session_state_contract import project_pending_interaction_facts
from zerg.services.session_state_facts_projector import authorize_exact_control_fact
from zerg.services.session_state_facts_projector import project_served_session_state_facts
from zerg.services.session_state_facts_projector import project_shadow_session_state_facts

_REPO_ROOT = Path(__file__).resolve().parents[2]
_CONTRACT_SCHEMA = yaml.safe_load((_REPO_ROOT / "schemas" / "session_state_contract.yml").read_text(encoding="utf-8"))

SCHEMA_STATE_CONTRACT_VERSION: int = int(_CONTRACT_SCHEMA["state_contract_version"])
SCHEMA_PRESENTATION_POLICY_VERSION: int = int(_CONTRACT_SCHEMA["presentation_policy_version"])
SCHEMA_ACTIVITY_STATES: frozenset[str] = frozenset(_CONTRACT_SCHEMA["enums"]["activity"])
SCHEMA_RUN_LIFECYCLES: frozenset[str] = frozenset(_CONTRACT_SCHEMA["enums"]["run_lifecycle"])
SCHEMA_CONNECTION_STATES: frozenset[str] = frozenset(_CONTRACT_SCHEMA["enums"]["connection"])
SCHEMA_ACTION_STATES: frozenset[str] = frozenset(_CONTRACT_SCHEMA["enums"]["action"])
SCHEMA_SIGNAL_STATES: frozenset[str] = frozenset(_CONTRACT_SCHEMA["enums"]["signal"])
SCHEMA_PRIMARY_KEYS: frozenset[str] = frozenset(_CONTRACT_SCHEMA["presentation"]["primary_keys"])
SCHEMA_ACCESS_KEYS: frozenset[str] = frozenset(_CONTRACT_SCHEMA["presentation"]["access_keys"])
SCHEMA_TRANSCRIPT_KEYS: frozenset[str] = frozenset(_CONTRACT_SCHEMA["presentation"]["transcript_keys"])
SCHEMA_PROVIDERS: tuple[str, ...] = tuple(_CONTRACT_SCHEMA["providers"])

_PROPTEST_SETTINGS = settings(
    max_examples=40,
    stateful_step_count=20,
    deadline=None,
    database=None,
)


def _sha256(seed: str) -> str:
    return hashlib.sha256(seed.encode("utf-8")).hexdigest()


def _heartbeat_payload(*, device_id: str, received_at: datetime, digest: str, seq: int) -> dict[str, Any]:
    return _validate_heartbeat_stamp(
        {
            "device_id": device_id,
            "received_at": received_at.isoformat(),
            "version": "engine-proptest",
            "last_ship_at": None,
            "last_ship_attempt_at": None,
            "last_ship_result": "ok",
            "last_ship_latency_ms": 5,
            "last_ship_http_status": 200,
            "spool_pending": 0,
            "spool_dead": 0,
            "parse_errors_1h": 0,
            "ship_attempts_1h": 1,
            "ship_successes_1h": 1,
            "ship_rate_limited_1h": 0,
            "ship_server_errors_1h": 0,
            "ship_payload_rejections_1h": 0,
            "ship_payload_too_large_1h": 0,
            "ship_retryable_client_errors_1h": 0,
            "ship_connect_errors_1h": 0,
            "ship_latency_p50_ms_1h": 5,
            "ship_latency_p95_ms_1h": 10,
            "disk_free_bytes": 1_000_000,
            "is_offline": 0,
            "raw_json": "{}",
            "sessions_digest": digest,
            "sessions_sequence": seq,
        }
    )


def _managed_lease_payload(
    *,
    session_id: str,
    provider: str,
    device_id: str,
    observed_at: datetime,
    sequence: int,
    state: str,
    lease_ttl_ms: int = 900_000,
) -> dict[str, Any]:
    return _validate_managed_lease(
        {
            "session_id": session_id,
            "provider": provider,
            "machine_id": device_id,
            "sequence": sequence,
            "state": state,
            "bridge_status": "ready",
            "thread_subscription_status": "subscribed",
            "observed_at": observed_at.isoformat(),
            "lease_ttl_ms": lease_ttl_ms,
        }
    )


def _exact_process_exit_evidence(*, session_id: str, run_id: str, provider: str, observed_at: datetime, seq: int) -> dict[str, Any]:
    process_role, source = RUN_EXIT_AUTHORITY[provider]
    fact = {
        "authority_class": "exact_process_exit",
        "provider": provider,
        "session_id": session_id,
        "run_id": run_id,
        "state": "ended",
        "end_reason": "process_gone",
        "process_role": process_role,
        "pid": 43123,
        "process_start_time": "2026-07-18T11:00:00Z",
        "boot_id": "boot-proptest",
        "source": source,
        "observed_at": observed_at.isoformat(),
    }
    return {
        "schema_version": 3,
        "run": [fact],
        "process_snapshot_scopes": [
            {
                "scope": "managed_state_files",
                "complete": True,
                "captured_at": observed_at.isoformat(),
                "machine_boot_id": "boot-proptest",
                "source": "managed_provider_scan",
                "failure_reason": None,
            }
        ],
        "identities": [
            {
                "fact_family": "run",
                "fact_index": 0,
                "subject_key": f"run:{run_id}",
                "source": source,
                "source_epoch": run_id,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": _sha256(f"{run_id}:exit:{seq}"),
                "evidence_hash": canonical_evidence_hash(fact),
            }
        ],
    }


class SessionStateProjectorMachine(RuleBasedStateMachine):
    """Stateful property test for fact reduction + session-state projection + evidence horizons."""

    def __init__(self) -> None:
        super().__init__()
        self._engine = None
        self.session_id = "session-proptest-1"
        self.mode: str = "helm"
        self.provider: str = "codex"
        self.now: datetime = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)
        self.run_counter = 0
        self.event_counter = 0
        self.active_run_id: str | None = None
        self.ended_run_ids: list[str] = []
        self.active_connection: tuple[str, str, str] | None = None
        self.closed = False
        self.thread_id = "thread-proptest-1"
        self.source_seq: dict[tuple[str, str], int] = {}
        self.unused_older_seqs: dict[tuple[str, str], list[int]] = {}
        self.last_observed_at: dict[tuple[str, str], datetime] = {}
        self.accepted_facts: list[ReducerFact] = []
        self.last_control_coords: tuple[str, str, str] | None = None
        self.last_control_valid_until: datetime | None = None
        self.supported_operations: set[str] = {"send_input", "interrupt", "terminate", "reattach", "resume", "fork_thread"}
        self.catalog_facts: dict[str, Any] = {}
        self.pending_interaction: SessionPendingInteractionFacts | None = None
        self.transcript: SessionTranscriptFacts = SessionTranscriptFacts(
            convergence="current",
            searchable=True,
            live_observation=True,
            last_append_at=self.now,
        )
        self.host: SessionHostFacts = SessionHostFacts(state="online", observed_at=self.now)

    def teardown(self) -> None:
        if self._engine is not None:
            self._engine.dispose()
            self._engine = None

    @initialize(
        mode=st.sampled_from(["helm", "console", "shadow"]),
        provider=st.sampled_from(SCHEMA_PROVIDERS),
        start_with_run=st.booleans(),
    )
    def init_session(self, mode: str, provider: str, start_with_run: bool) -> None:
        self._engine = create_catalog_engine("sqlite://")
        initialize_catalog_schema(self._engine)
        self.mode = mode
        self.provider = provider
        self.now = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)
        self.closed = False
        self.run_counter = 0
        self.event_counter = 0
        self.active_run_id = None
        self.ended_run_ids = []
        self.active_connection = None
        self.source_seq = {}
        self.unused_older_seqs = {}
        self.last_observed_at = {}
        self.accepted_facts = []
        with self._engine.begin() as conn:
            conn.execute(
                LiveSessionThread.__table__.insert().values(
                    id=self.thread_id,
                    session_id=self.session_id,
                    provider=provider,
                    branch_kind="root",
                    is_primary=1,
                    created_at=self.now,
                    updated_at=self.now,
                )
            )
        self.last_control_coords = None
        self.last_control_valid_until = None
        self.pending_interaction = None
        self.transcript = SessionTranscriptFacts(
            convergence="current",
            searchable=True,
            live_observation=(mode != "shadow"),
            last_append_at=self.now,
        )
        self.host = SessionHostFacts(state="online", observed_at=self.now)

        origin_kind = "console" if mode == "console" else None
        launch_surface = "web" if mode == "console" else ("cli" if mode == "helm" else None)
        readiness: dict[str, Any] | None = None
        if mode == "helm":
            readiness = {"state": "adopted", "execution_lifetime": "live_control"}
        elif mode == "console":
            readiness = {"state": "adopted", "execution_lifetime": "one_shot"}

        self.catalog_facts = {
            "catalog": {
                "provider": provider,
                "cwd": "/workspace/longhouse",
                "started_at": self.now.isoformat(),
                "closed_at": None,
                "close_reason": None,
                "origin_kind": origin_kind,
                "launch_surface": launch_surface,
                "last_activity_at": self.now.isoformat(),
                "turn_state": None,
                "last_console_result_at": None,
                "last_console_result_outcome": None,
                "last_read_at": None,
                "done_at": None,
                "last_user_input_at": self.now.isoformat(),
                "permission_mode_source": "cli_launch" if mode == "helm" else None,
            },
            "readiness": readiness,
            "latest_run": None,
            "connections": [],
            "runtime": {
                "run_id": None,
                "terminal_state": None,
                "terminal_reason": None,
                "last_asserted_at": None,
            },
            "console_control": {
                "turn_state": "idle",
                "machine_online": True,
                "adapter_available": True,
                "execution_target_available": True,
                "interrupt_adapter_available": True,
                "invocation_close_adapter_available": True,
                "closed": False,
            },
            "resume": {"provider_session_id": f"native-{provider}-1"},
        }
        if start_with_run:
            self._open_new_run(initial_launch_pending=(mode == "helm"))

    def _open_new_run(self, *, initial_launch_pending: bool) -> str:
        self.run_counter += 1
        run_id = f"run-{self.run_counter}"
        self.active_run_id = run_id
        launch_origin = (
            "console_turn" if self.mode == "console" else ("longhouse_continued" if self.run_counter > 1 else "longhouse_spawned")
        )
        if self.mode == "shadow":
            launch_origin = "unmanaged"
        self.catalog_facts["latest_run"] = {
            "id": run_id,
            "started_at": self.now.isoformat(),
            "ended_at": None,
            "launch_origin": launch_origin,
            "exit_status": None,
        }
        self.catalog_facts["runtime"] = {
            "run_id": run_id,
            "terminal_state": None,
            "terminal_reason": None,
            "last_asserted_at": None,
        }
        assert self._engine is not None
        with self._engine.begin() as conn:
            conn.execute(
                LiveSessionRun.__table__.insert().values(
                    id=run_id,
                    thread_id=self.thread_id,
                    provider=self.provider,
                    host_id="cinder",
                    launch_origin=launch_origin,
                    started_at=self.now + timedelta(microseconds=self.run_counter),
                )
            )
        if self.mode == "helm":
            conn_id = f"conn-{self.run_counter}"
            lease_gen = f"lease-{self.run_counter}"
            self.active_connection = (run_id, conn_id, lease_gen)
            self.last_control_coords = self.active_connection
            self.last_control_valid_until = None
            with self._engine.begin() as conn:
                conn.execute(
                    LiveSessionConnection.__table__.insert().values(
                        run_id=run_id,
                        adapter_connection_id=conn_id,
                        lease_generation=lease_gen,
                        control_plane=f"{self.provider}_channel",
                        acquisition_kind="spawned_control",
                        state="attached",
                        device_id="cinder",
                        can_send_input=1,
                        can_interrupt=1,
                        can_terminate=1,
                        can_tail_output=1,
                        can_resume=1,
                        acquired_at=self.now,
                        last_health_at=self.now,
                    )
                )
            self.catalog_facts["connections"].append(
                {
                    "run_id": run_id,
                    "adapter_connection_id": conn_id,
                    "lease_generation": lease_gen,
                    "control_plane": f"{self.provider}_channel",
                    "acquisition_kind": "spawned_control",
                    "state": "attached",
                    "released_at": None,
                    "last_health_at": self.now.isoformat(),
                    "can_resume": True,
                }
            )
            self.catalog_facts["readiness"] = {
                "state": "pending" if initial_launch_pending else "adopted",
                "execution_lifetime": "live_control",
            }
        elif self.mode == "console":
            self.catalog_facts["console_control"]["turn_state"] = "starting" if initial_launch_pending else "active"
        return run_id

    def _reduce(self, fact: ReducerFact, *, received_at: datetime | None = None) -> Any:
        assert self._engine is not None
        effective_received = received_at or self.now
        with self._engine.begin() as conn:
            seq = _advance_commit_seq(conn, effective_received)
            return apply_state_from_facts(conn, [fact], received_at=effective_received, commit_seq=seq)

    def _read_heads(self) -> tuple[int, list[dict[str, Any]]]:
        assert self._engine is not None
        with self._engine.connect() as conn:
            return read_typed_session_heads(conn, session_id=self.session_id)

    @rule(initial_launch_pending=st.booleans())
    @precondition(lambda self: self.active_run_id is None and not self.closed)
    def start_run(self, initial_launch_pending: bool) -> None:
        self._open_new_run(initial_launch_pending=initial_launch_pending)

    @rule(
        terminal_state=st.sampled_from(["process_gone", "session_ended", "run_completed", "run_failed", "run_cancelled"]),
        exit_status=st.sampled_from([None, "exit_0", "exit_137", "provider_exit", "auth_required", "run_failed"]),
    )
    @precondition(lambda self: self.active_run_id is not None)
    def end_run(self, terminal_state: str, exit_status: str | None) -> None:
        run_id = self.active_run_id
        assert run_id is not None
        self.catalog_facts["latest_run"]["ended_at"] = self.now.isoformat()
        self.catalog_facts["latest_run"]["exit_status"] = exit_status
        self.catalog_facts["runtime"]["run_id"] = run_id
        self.catalog_facts["runtime"]["terminal_state"] = terminal_state
        self.catalog_facts["runtime"]["terminal_reason"] = exit_status or terminal_state
        for conn in self.catalog_facts["connections"]:
            if conn["run_id"] == run_id and conn["released_at"] is None:
                conn["state"] = "ended"
                conn["released_at"] = self.now.isoformat()
        assert self._engine is not None
        with self._engine.begin() as db_conn:
            db_conn.execute(
                LiveSessionRun.__table__.update()
                .where(LiveSessionRun.__table__.c.id == run_id)
                .values(ended_at=self.now, exit_status=exit_status)
            )
            db_conn.execute(
                LiveSessionConnection.__table__.update()
                .where(
                    LiveSessionConnection.__table__.c.run_id == run_id,
                    LiveSessionConnection.__table__.c.released_at.is_(None),
                )
                .values(state="ended", released_at=self.now)
            )
        if self.mode == "console":
            self.catalog_facts["console_control"]["turn_state"] = "idle"
            self.catalog_facts["catalog"]["last_console_result_at"] = self.now.isoformat()
            self.catalog_facts["catalog"]["last_console_result_outcome"] = "failed" if terminal_state == "run_failed" else "completed"
        self.ended_run_ids.append(run_id)
        self.active_run_id = None
        self.active_connection = None

    @rule(
        kind=st.sampled_from(["thinking", "running", "idle", "needs_user", "blocked", "stalled", "unrecognized_vendor_phase"]),
        tool_name=st.sampled_from([None, "Bash", "Read", "Edit", "mcp_tool"]),
        delay_seconds=st.sampled_from([0, 5, 65]),
        delivery=st.sampled_from(["in_order", "out_of_order_stale", "conflicting_position"]),
        target_old_run=st.booleans(),
        source=st.sampled_from(["phase_ledger", "provider_hook"]),
    )
    def emit_activity_observation(
        self,
        kind: str,
        tool_name: str | None,
        delay_seconds: int,
        delivery: str,
        target_old_run: bool,
        source: str,
    ) -> None:
        if target_old_run and self.ended_run_ids:
            run_id = self.ended_run_ids[-1]
        elif self.active_run_id is not None:
            run_id = self.active_run_id
        elif self.ended_run_ids:
            run_id = self.ended_run_ids[-1]
        else:
            run_id = "run-unbound"

        self.event_counter += 1
        seq_key = (source, run_id)
        prev_seq = self.source_seq.get(seq_key, 0)
        prev_obs = self.last_observed_at.get(seq_key)
        unused = self.unused_older_seqs.setdefault(seq_key, [])
        latest_run_id = self.catalog_facts["latest_run"]["id"] if self.catalog_facts.get("latest_run") else None
        is_stale_run = latest_run_id is not None and run_id != latest_run_id

        expect_stale = False
        expect_conflict = False
        if delivery == "out_of_order_stale" and prev_obs is not None:
            seq = unused.pop() if unused else max(prev_seq - 1, 1)
            observed_at = prev_obs - timedelta(seconds=10)
            expect_stale = not is_stale_run
        elif delivery == "conflicting_position" and prev_obs is not None:
            seq = prev_seq
            observed_at = prev_obs
            expect_conflict = not is_stale_run
        else:
            skipped = prev_seq + 1
            seq = prev_seq + 2
            self.source_seq[seq_key] = seq
            unused.append(skipped)
            candidate_obs = self.now - timedelta(seconds=delay_seconds)
            observed_at = max(candidate_obs, prev_obs + timedelta(microseconds=1)) if prev_obs is not None else candidate_obs
            self.last_observed_at[seq_key] = observed_at

        valid_until = observed_at + timedelta(seconds=90)
        value: dict[str, Any] = {
            "authority_class": "provider_runtime",
            "provider": self.provider,
            "session_id": self.session_id,
            "run_id": run_id,
            "kind": kind,
            "raw_kind": kind,
            "tool_name": tool_name if kind == "running" else None,
            "source": source,
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        }
        fact = ReducerFact(
            family="activity",
            subject_key=f"run:{run_id}",
            source=source,
            source_epoch=run_id,
            source_seq=seq,
            dedupe_key=_sha256(f"act:{run_id}:{source}:{seq}:{self.event_counter}"),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=observed_at,
            session_id=self.session_id,
            valid_until=valid_until,
        )
        res = self._reduce(fact, received_at=self.now)
        if is_stale_run:
            assert res.changed_heads == 0, f"Stale run activity mutated latest run state: {res}"
        elif expect_stale:
            assert res.stale == 1 and res.changed_heads == 0 and res.conflicts == 0, f"Out-of-order fact not treated as stale: {res}"
        elif expect_conflict:
            assert res.changed_heads == 0, f"Conflicting position mutated head: {res}"
        else:
            assert res.changed_heads == 1 and res.conflicts == 0, f"Fresh ordered fact rejected: {res}"
            if len(self.accepted_facts) < 16:
                self.accepted_facts.append(fact)

            # Mirror tool start / tool end in folded turn_state on accepted activity transitions.
            if kind == "running" and tool_name is not None:
                self.catalog_facts["catalog"]["turn_state"] = json.dumps(
                    {
                        "turn_at_us": int(self.now.timestamp() * 1_000_000),
                        "ended": False,
                        "open": [{"id": f"tc-{self.event_counter}", "tool": tool_name, "at_us": int(self.now.timestamp() * 1_000_000)}],
                    }
                )
            elif kind in {"idle", "needs_user"}:
                self.catalog_facts["catalog"]["turn_state"] = json.dumps(
                    {
                        "turn_at_us": int(self.now.timestamp() * 1_000_000),
                        "ended": True,
                        "open": [],
                    }
                )

    @rule(
        state=st.sampled_from(["attached", "degraded", "detached"]),
        lease_ttl_ms=st.sampled_from([30_000, 60_000, 900_000]),
        grants=st.sampled_from(
            [
                [],
                ["interrupt", "send_input"],
                ["interrupt", "resume", "send_input", "terminate"],
            ]
        ),
        terminal_attached=st.sampled_from([None, True, False]),
        refresh_connection_health=st.booleans(),
    )
    @precondition(lambda self: self.mode == "helm" and self.active_connection is not None)
    def emit_control_heartbeat(
        self,
        state: str,
        lease_ttl_ms: int,
        grants: list[str],
        terminal_attached: bool | None,
        refresh_connection_health: bool,
    ) -> None:
        assert self.active_connection is not None
        run_id, conn_id, lease_gen = self.active_connection
        self.event_counter += 1
        ctrl_key = ("control", conn_id)
        prev_ctrl_obs = self.last_observed_at.get(ctrl_key)
        observed_at = max(self.now, prev_ctrl_obs + timedelta(microseconds=1)) if prev_ctrl_obs is not None else self.now
        self.last_observed_at[ctrl_key] = observed_at
        valid_until = observed_at + timedelta(milliseconds=lease_ttl_ms)
        value: dict[str, Any] = {
            "authority_class": "provider_control",
            "provider": self.provider,
            "session_id": self.session_id,
            "run_id": run_id,
            "connection_id": conn_id,
            "lease_generation": lease_gen,
            "granted_operations": grants,
            "state": state,
            "lease_ttl_ms": lease_ttl_ms,
            "source": "provider_control",
            "observed_at": observed_at.isoformat(),
        }
        if terminal_attached is not None:
            value["terminal_attached"] = terminal_attached
        fact = ReducerFact(
            family="control",
            subject_key=f"connection:{conn_id}:{lease_gen}",
            source="provider_control",
            source_epoch=lease_gen,
            source_seq=self.event_counter,
            dedupe_key=_sha256(f"ctrl:{conn_id}:{lease_gen}:{self.event_counter}"),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=observed_at,
            session_id=self.session_id,
            valid_until=valid_until,
        )
        res = self._reduce(fact, received_at=self.now)
        assert res.changed_heads == 1
        self.last_control_coords = self.active_connection
        self.last_control_valid_until = valid_until
        if len(self.accepted_facts) < 16:
            self.accepted_facts.append(fact)

        if refresh_connection_health:
            for conn in self.catalog_facts["connections"]:
                if conn["run_id"] == run_id and conn["adapter_connection_id"] == conn_id:
                    conn["state"] = state
                    conn["last_health_at"] = self.now.isoformat()
            assert self._engine is not None
            with self._engine.begin() as db_conn:
                db_conn.execute(
                    LiveSessionConnection.__table__.update()
                    .where(
                        LiveSessionConnection.__table__.c.run_id == run_id,
                        LiveSessionConnection.__table__.c.adapter_connection_id == conn_id,
                    )
                    .values(state=state, last_health_at=self.now)
                )

        # Adopting a pending launch once control heartbeats arrive.
        if self.catalog_facts.get("readiness") and self.catalog_facts["readiness"].get("state") == "pending":
            self.catalog_facts["readiness"]["state"] = "adopted"

    @rule(
        count=st.integers(min_value=0, max_value=3),
        kind=st.sampled_from(["subagent", "shell"]),
        blocks_parent=st.booleans(),
    )
    @precondition(lambda self: self.active_run_id is not None)
    def emit_delegation_observation(self, count: int, kind: str, blocks_parent: bool) -> None:
        assert self.active_run_id is not None
        run_id = self.active_run_id
        self.event_counter += 1
        del_key = ("delegation", run_id)
        prev_del_obs = self.last_observed_at.get(del_key)
        observed_at = max(self.now, prev_del_obs + timedelta(microseconds=1)) if prev_del_obs is not None else self.now
        self.last_observed_at[del_key] = observed_at
        valid_until = observed_at + timedelta(seconds=120)
        items = [
            {
                "id": f"worker-{self.event_counter}-{idx}",
                "kind": kind,
                "status": "running",
                "description": f"background {kind} {idx}",
            }
            for idx in range(count)
        ]
        value: dict[str, Any] = {
            "authority_class": "provider_runtime",
            "provider": self.provider,
            "session_id": self.session_id,
            "run_id": run_id,
            "count": count,
            "kinds": {kind: count} if count > 0 else {},
            "items": items,
            "blocks_parent": blocks_parent and count > 0,
            "source": "delegation_registry",
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        }
        fact = ReducerFact(
            family="delegation",
            subject_key=f"run:{run_id}",
            source="delegation_registry",
            source_epoch=run_id,
            source_seq=self.event_counter,
            dedupe_key=_sha256(f"del:{run_id}:{self.event_counter}"),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=observed_at,
            session_id=self.session_id,
            valid_until=valid_until,
        )
        res = self._reduce(fact, received_at=self.now)
        assert res.changed_heads == 1

    @rule(contract_state=st.sampled_from(["valid", "invalid"]))
    def emit_continuation_observation(self, contract_state: str) -> None:
        self.event_counter += 1
        cont_key = ("continuation", self.session_id)
        prev_cont_obs = self.last_observed_at.get(cont_key)
        observed_at = max(self.now, prev_cont_obs + timedelta(microseconds=1)) if prev_cont_obs is not None else self.now
        self.last_observed_at[cont_key] = observed_at
        valid_until = observed_at + timedelta(minutes=20)
        value: dict[str, Any] = {
            "authority_class": "retained_launch_contract",
            "provider": self.provider,
            "session_id": self.session_id,
            "provider_session_id": f"native-{self.provider}-1",
            "cwd": "/workspace/longhouse",
            "contract_state": contract_state,
            "unavailable_reason": None if contract_state == "valid" else "contract_missing",
            "source": "managed_resume_contract_scan",
            "raw_locator": f"/state/contracts/{self.provider}/{self.session_id}.json",
            "observed_at": observed_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        }
        fact = ReducerFact(
            family="continuation",
            subject_key=f"resume:{self.session_id}",
            source="managed_resume_contract_scan",
            source_epoch="continuation-epoch-1",
            source_seq=self.event_counter,
            dedupe_key=_sha256(f"cont:{self.session_id}:{self.event_counter}"),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=observed_at,
            session_id=self.session_id,
            valid_until=valid_until,
        )
        res = self._reduce(fact, received_at=self.now)
        assert res.changed_heads == 1 or res.continuation_coalesced == 1

    @rule()
    def emit_status_assertion(self) -> None:
        self.catalog_facts["runtime"]["last_asserted_at"] = self.now.isoformat()

    @rule(index=st.integers(min_value=0, max_value=15))
    @precondition(lambda self: bool(self.accepted_facts))
    def replay_duplicate_observation(self, index: int) -> None:
        fact = self.accepted_facts[index % len(self.accepted_facts)]
        res = self._reduce(fact, received_at=self.now)
        assert res.changed_heads == 0, f"Duplicate fact mutated heads: {res}"
        assert res.conflicts == 0, f"Exact duplicate fact caused a conflict: {res}"

    @rule(
        kind=st.sampled_from(["structured_question", "permission_prompt", "plan_approval"]),
        can_respond=st.booleans(),
    )
    def open_structured_interaction(self, kind: str, can_respond: bool) -> None:
        self.event_counter += 1
        self.pending_interaction = project_pending_interaction_facts(
            {
                "id": f"req-{self.event_counter}",
                "status": "pending",
                "kind": kind,
                "occurred_at": self.now,
                "can_respond": can_respond,
            }
        )

    @rule()
    @precondition(lambda self: self.pending_interaction is not None)
    def resolve_structured_interaction(self) -> None:
        self.pending_interaction = project_pending_interaction_facts(
            {
                "id": self.pending_interaction.id if self.pending_interaction is not None else "req-resolved",
                "status": "resolved",
                "kind": "structured_question",
                "resolved_at": self.now,
                "can_respond": False,
            }
        )
        assert self.pending_interaction is None

    @rule(delta_seconds=st.sampled_from([1, 14, 15, 16, 61, 300, 901, 3600, 43201]))
    def advance_clock(self, delta_seconds: int) -> None:
        self.now = self.now + timedelta(seconds=delta_seconds)

    @rule(
        host_state=st.sampled_from(["online", "stale", "offline", "unknown"]),
        convergence=st.sampled_from(["current", "lagging", "unknown"]),
        live_observation=st.booleans(),
        advance_transcript_time=st.booleans(),
    )
    def update_host_and_transcript(
        self,
        host_state: str,
        convergence: str,
        live_observation: bool,
        advance_transcript_time: bool,
    ) -> None:
        self.host = SessionHostFacts(state=host_state, observed_at=self.now)
        self.transcript = SessionTranscriptFacts(
            convergence=convergence,
            searchable=True,
            live_observation=live_observation,
            last_append_at=self.now,
        )
        if advance_transcript_time:
            self.catalog_facts["catalog"]["last_activity_at"] = self.now.isoformat()
        if self.mode == "console":
            self.catalog_facts["console_control"]["machine_online"] = host_state == "online"

    @rule(turn_state=st.sampled_from(["queued", "starting", "active", "draining", "idle"]))
    @precondition(lambda self: self.mode == "console" and self.active_run_id is not None)
    def update_console_turn_state(self, turn_state: str) -> None:
        self.catalog_facts["console_control"]["turn_state"] = turn_state

    @rule(close_reason=st.sampled_from(["user_closed", "api_closed"]))
    @precondition(lambda self: not self.closed)
    def close_session(self, close_reason: str) -> None:
        self.closed = True
        self.catalog_facts["catalog"]["closed_at"] = self.now.isoformat()
        self.catalog_facts["catalog"]["close_reason"] = close_reason
        self.catalog_facts["console_control"]["closed"] = True

    @invariant()
    def check_projection_invariants(self) -> None:
        commit_seq, heads = self._read_heads()

        # 1. Pure determinism: projecting the exact same snapshot twice produces identical output.
        facts_a = project_served_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=self.catalog_facts,
            heads=heads,
            supported_operations=self.supported_operations,
            pending_interaction=self.pending_interaction,
            transcript=self.transcript,
            host=self.host,
            now=self.now,
        )
        facts_b = project_served_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=self.catalog_facts,
            heads=heads,
            supported_operations=self.supported_operations,
            pending_interaction=self.pending_interaction,
            transcript=self.transcript,
            host=self.host,
            now=self.now,
        )
        assert facts_a == facts_b
        assert facts_a.model_dump(mode="json") == facts_b.model_dump(mode="json")

        shadow_a = project_shadow_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=self.catalog_facts,
            heads=heads,
            supported_operations=self.supported_operations,
            now=self.now,
        )
        shadow_b = project_shadow_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=self.catalog_facts,
            heads=heads,
            supported_operations=self.supported_operations,
            now=self.now,
        )
        assert shadow_a == shadow_b

        # 2. Projected vocabulary always belongs to schemas/session_state_contract.yml.
        assert facts_a.state_contract_version == SCHEMA_STATE_CONTRACT_VERSION
        assert facts_a.presentation_policy_version == SCHEMA_PRESENTATION_POLICY_VERSION
        assert facts_a.activity.state in SCHEMA_ACTIVITY_STATES
        if facts_a.run is not None:
            assert facts_a.run.lifecycle in SCHEMA_RUN_LIFECYCLES
        assert facts_a.control.connection in SCHEMA_CONNECTION_STATES
        for action_name in ("start_turn", "send_input", "interrupt", "terminate", "reattach", "resume", "branch"):
            action = getattr(facts_a.control.actions, action_name)
            assert action.state in SCHEMA_ACTION_STATES
        assert facts_a.presentation.signal.state in SCHEMA_SIGNAL_STATES
        if facts_a.presentation.primary is not None:
            assert facts_a.presentation.primary.key in SCHEMA_PRIMARY_KEYS
        if facts_a.presentation.access is not None:
            assert facts_a.presentation.access.key in SCHEMA_ACCESS_KEYS
        if facts_a.presentation.transcript is not None:
            assert facts_a.presentation.transcript.key in SCHEMA_TRANSCRIPT_KEYS

        # 3. Ownership-horizon / no-fabrication invariants.
        latest_run = self.catalog_facts.get("latest_run")
        if latest_run is not None:
            if latest_run.get("ended_at") is None:
                assert facts_a.run is not None
                assert facts_a.run.lifecycle != "ended", "Unended run fabricated as ended"
            else:
                assert facts_a.run is not None
                assert facts_a.run.lifecycle == "ended", "Ended run did not project as ended"

        # Expired or missing activity reads as unknown (never fabricated active or idle).
        if facts_a.activity.valid_until is None or facts_a.activity.valid_until <= self.now:
            assert facts_a.activity.state == "unknown", (
                f"Activity with expired/missing valid_until={facts_a.activity.valid_until} at now={self.now} "
                f"projected as {facts_a.activity.state}"
            )

        # Shadow sessions never claim owned control; missing/expired Helm control never fabricates disconnected.
        if facts_a.mode == "shadow":
            assert facts_a.control.ownership == "unowned"
            assert facts_a.control.connection == "not_applicable"
        elif facts_a.mode == "helm" and shadow_a.control is None:
            assert facts_a.control.connection == "unknown", (
                f"Missing/expired Helm control fabricated connection={facts_a.control.connection!r}"
            )

        # Unended non-Console run with no current control lease, no fresh active work, and no pending launch reads unknown.
        if (
            facts_a.mode != "console"
            and latest_run is not None
            and latest_run.get("ended_at") is None
            and shadow_a.control is None
            and shadow_a.activity.state not in {"thinking", "executing", "blocked"}
            and not (shadow_a.launch is not None and shadow_a.launch.state in {"pending", "dispatched"})
        ):
            assert facts_a.run is not None
            assert facts_a.run.lifecycle == "unknown", f"Stale unended non-Console run fabricated lifecycle={facts_a.run.lifecycle!r}"

        # Missing/expired activity never fabricates `idle` or `ended` on an unended run unless helm_idle_persists applies.
        if (
            facts_a.disposition.state == "open"
            and facts_a.activity.state == "unknown"
            and facts_a.run is not None
            and facts_a.run.lifecycle != "ended"
            and not helm_idle_persists(mode=facts_a.mode, run=facts_a.run, activity=facts_a.activity, control=facts_a.control)
            and facts_a.presentation.primary is not None
        ):
            assert facts_a.presentation.primary.key not in {"idle", "ended"}, (
                f"Expired/missing activity fabricated primary={facts_a.presentation.primary!r}"
            )

        # 4. Ordinary provider `needs_user` and `blocked` without an explicit structured interaction.
        if facts_a.activity.raw_kind in {"needs_user", "blocked"} and facts_a.activity.state != "unknown":
            assert facts_a.activity.state == "quiescent", (
                f"Raw {facts_a.activity.raw_kind!r} must normalize to quiescent, got {facts_a.activity.state!r}"
            )
        if facts_a.activity.raw_kind == "needs_user" and facts_a.presentation.primary is not None:
            if facts_a.presentation.primary.key == "idle":
                assert facts_a.presentation.primary.label == "Idle"
            elif facts_a.presentation.primary.key == "no_recent_activity":
                assert facts_a.presentation.primary.label == "Last observed idle", (
                    f"Expired needs_user leaked unexpected wording: {facts_a.presentation.primary.label!r}"
                )
        if self.pending_interaction is None or not self.pending_interaction.can_respond:
            assert facts_a.has_answerable_pending_interaction is False
            if facts_a.presentation.primary is not None:
                assert facts_a.presentation.primary.key not in {"needs_answer", "needs_approval"}, (
                    f"Fabricated interaction headline {facts_a.presentation.primary!r} without answerable structured interaction"
                )
        elif (
            facts_a.disposition.state == "open"
            and not (facts_a.launch is not None and facts_a.launch.state in {"failed", "abandoned"})
            and not (facts_a.run is not None and facts_a.run.lifecycle == "starting")
        ):
            expected_key = "needs_answer" if self.pending_interaction.kind == "question" else "needs_approval"
            assert facts_a.presentation.primary is not None
            assert facts_a.presentation.primary.key == expected_key
            assert facts_a.presentation.signal.state == "attention"
            assert facts_a.has_answerable_pending_interaction is True

        # 5. Transcript lag is independent of provider activity and projects only transcript_lagging.
        if self.transcript.convergence == "lagging":
            assert facts_a.presentation.transcript is not None
            assert facts_a.presentation.transcript.key == "transcript_lagging"
        else:
            assert facts_a.presentation.transcript is None

        # 6. Closed disposition dominance and monotonicity.
        if self.closed:
            assert facts_a.disposition.state == "closed"
            assert facts_a.presentation.primary is not None
            assert facts_a.presentation.primary.key == "closed"
            assert facts_a.presentation.signal.state == "closed"
            assert facts_a.presentation.access is None
            assert facts_a.working_set == "history"
            assert facts_a.unread is False

        # 7. Exact control authorization fails closed whenever the exact control head is missing or expired.
        if self.last_control_coords is not None and (self.last_control_valid_until is None or self.last_control_valid_until <= self.now):
            run_id, conn_id, lease_gen = self.last_control_coords
            auth = authorize_exact_control_fact(
                session_id=self.session_id,
                run_id=run_id,
                provider=self.provider,
                connection_id=conn_id,
                lease_generation=lease_gen,
                operation="send_input",
                heads=heads,
                supported_operations=self.supported_operations,
                now=self.now,
            )
            assert auth.allowed is False, f"Expired/missing control head still authorized send_input: {auth}"


class CatalogdRunOwnershipMachine(RuleBasedStateMachine):
    """Stateful property test for catalogd run ownership, admission, and Helm/Console mode invariants."""

    def __init__(self) -> None:
        super().__init__()
        self._tmp_dir: Path | None = None
        self._engine = None
        self.store: CatalogStore | None = None
        self.owner_id = 7
        self.device_id = "cinder"
        self.cwd = "/workspace/longhouse"
        self.project = "longhouse"
        self.provider = "claude"
        self.initial_mode = "helm"
        self.initial_permission_mode = "provider_local"
        self.initial_permission_mode_source: str | None = None
        self.initial_provider_config: dict[str, Any] = {}
        self.session_id = ""
        self.thread_id = ""
        self.provider_thread_id = ""
        self.now: datetime = datetime.now(UTC).replace(microsecond=0)
        self.seq = 0
        self.observed_ended_runs: dict[str, datetime] = {}
        self.all_known_run_ids: set[str] = set()
        self.known_helm_run_ids: list[str] = []
        self.known_resume_attempts: list[str] = []
        self.known_console_requests: list[tuple[str, str]] = []
        self.pending_interaction_keys: list[str] = []

    def teardown(self) -> None:
        if self._engine is not None:
            self._engine.dispose()
            self._engine = None
        self.store = None
        if self._tmp_dir is not None:
            shutil.rmtree(self._tmp_dir, ignore_errors=True)
            self._tmp_dir = None

    @initialize(
        initial_mode=st.sampled_from(["helm", "console"]),
        permission_mode=st.sampled_from(["provider_local", "bypass"]),
        provider=st.sampled_from(["claude", "codex"]),
    )
    def init_conversation(self, initial_mode: str, permission_mode: str, provider: str) -> None:
        self._tmp_dir = Path(tempfile.mkdtemp(prefix="lh-proptest-catalogd-"))
        self._engine = create_catalog_engine(self._tmp_dir / "catalog.db")
        initialize_catalog_schema(self._engine)
        with Session(self._engine) as db:
            db.add(LiveUser(id=self.owner_id, email="owner@example.com", is_active=True))
            db.commit()
        self.store = CatalogStore(self._engine)
        self.provider = provider
        self.initial_mode = initial_mode
        self.initial_permission_mode = permission_mode
        self.now = datetime.now(UTC).replace(microsecond=0)
        self.seq = 0
        self.observed_ended_runs = {}
        self.all_known_run_ids = set()
        self.known_helm_run_ids = []
        self.known_resume_attempts = []
        self.known_console_requests = []
        self.pending_interaction_keys = []

        session_uuid = uuid4()
        self.session_id = str(session_uuid)
        self.provider_thread_id = f"{provider}-native-{uuid4().hex[:12]}"

        if initial_mode == "helm":
            provider_config = {"permission_mode": permission_mode, "model": f"{provider}-test-model"}
            created = self.store.create_local_launch(
                launch={
                    "owner_id": self.owner_id,
                    "git_repo": "cipher982/longhouse",
                    "git_branch": "main",
                    "started_at": self.now,
                    "expires_at": self.now + timedelta(minutes=5),
                    "plan": {
                        "session_id": self.session_id,
                        "provider": provider,
                        "provider_session_id": self.provider_thread_id,
                        "device_id": self.device_id,
                        "cwd": self.cwd,
                        "project": self.project,
                        "display_name": "Helm session",
                        "managed_session_name": f"{provider}-helm-1",
                        "permission_mode": permission_mode,
                        "launch_actor": "human_ui",
                        "launch_surface": "cli",
                        "managed_transport": "claude_channel" if provider == "claude" else "codex_app_server",
                        "attach_command": f"longhouse {provider} --resume {self.provider_thread_id}",
                        "provider_config": provider_config,
                    },
                }
            )
            assert created["created"] is True
            run_id = str(created["run_id"])
            self.all_known_run_ids.add(run_id)
            self.known_helm_run_ids.append(run_id)
            with Session(self._engine) as db:
                catalog = db.get(LiveSessionCatalog, self.session_id)
                assert catalog is not None and catalog.primary_thread_id is not None
                self.thread_id = str(catalog.primary_thread_id)
                self.initial_permission_mode = str(catalog.permission_mode)
                self.initial_permission_mode_source = catalog.permission_mode_source
                thread = db.get(LiveSessionThread, self.thread_id)
                assert thread is not None
                self.initial_provider_config = json.loads(thread.provider_config_json or "{}")
        else:
            thread_uuid = uuid4()
            self.thread_id = str(thread_uuid)
            created = self.store.create_console_session(
                data={
                    "session_id": self.session_id,
                    "thread_id": self.thread_id,
                    "owner_id": self.owner_id,
                    "provider": provider,
                    "device_id": self.device_id,
                    "cwd": self.cwd,
                    "project": self.project,
                    "provider_config": {"permission_mode": permission_mode, "model": f"{provider}-test-model"},
                    "started_at": self.now,
                }
            )
            assert created["created"] is True
            with Session(self._engine) as db:
                catalog = db.get(LiveSessionCatalog, self.session_id)
                assert catalog is not None
                self.initial_permission_mode = str(catalog.permission_mode)
                self.initial_permission_mode_source = catalog.permission_mode_source
                thread = db.get(LiveSessionThread, self.thread_id)
                assert thread is not None
                self.initial_provider_config = json.loads(thread.provider_config_json or "{}")

    def _open_runs(self) -> list[LiveSessionRun]:
        assert self._engine is not None
        with Session(self._engine) as db:
            return (
                db.query(LiveSessionRun)
                .filter(LiveSessionRun.thread_id == self.thread_id, LiveSessionRun.ended_at.is_(None))
                .order_by(LiveSessionRun.started_at.asc(), LiveSessionRun.id.asc())
                .all()
            )

    def _active_console_turn(self) -> LiveConsoleTurn | None:
        assert self._engine is not None
        with Session(self._engine) as db:
            return (
                db.query(LiveConsoleTurn)
                .filter(
                    LiveConsoleTurn.thread_id == self.thread_id,
                    LiveConsoleTurn.state.in_(("starting", "active", "draining")),
                )
                .order_by(LiveConsoleTurn.created_at.asc(), LiveConsoleTurn.id.asc())
                .first()
            )

    @rule(outcome_state=st.sampled_from(["adopted", "failed"]))
    @precondition(lambda self: bool(self.known_helm_run_ids))
    def finish_helm_launch(self, outcome_state: str) -> None:
        assert self.store is not None
        run_id = self.known_helm_run_ids[-1]
        self.store.finish_local_launch(
            outcome={
                "session_id": self.session_id,
                "run_id": run_id,
                "owner_id": self.owner_id,
                "device_id": self.device_id,
                "state": outcome_state,
                "error_code": "launch_boom" if outcome_state == "failed" else None,
                "error_message": "launch failed" if outcome_state == "failed" else None,
                "observed_at": self.now,
            }
        )

    @rule()
    def attempt_helm_resume(self) -> None:
        assert self.store is not None
        self.seq += 1
        attempt_id = f"resume-{self.seq}-{uuid4().hex[:8]}"
        res = self.store.resume_local_launch(
            resume={
                "session_id": self.session_id,
                "resume_attempt_id": attempt_id,
                "provider": self.provider,
                "provider_thread_id": self.provider_thread_id,
                "device_id": self.device_id,
                "cwd": self.cwd,
                "owner_id": self.owner_id,
                "started_at": self.now,
                "expires_at": self.now + timedelta(minutes=5),
                "launch_actor": "human_ui",
                "launch_surface": "cli",
            }
        )
        if res.get("created") is True:
            new_run_id = str(res["run_id"])
            assert new_run_id not in self.observed_ended_runs, "Resume reused an ended run_id"
            self.all_known_run_ids.add(new_run_id)
            self.known_helm_run_ids.append(new_run_id)
            if len(self.known_resume_attempts) < 6:
                self.known_resume_attempts.append(attempt_id)

    @rule(index=st.integers(min_value=0, max_value=5), mutate_cwd=st.booleans())
    @precondition(lambda self: bool(self.known_resume_attempts))
    def replay_helm_resume(self, index: int, mutate_cwd: bool) -> None:
        assert self.store is not None
        attempt_id = self.known_resume_attempts[index % len(self.known_resume_attempts)]
        res = self.store.resume_local_launch(
            resume={
                "session_id": self.session_id,
                "resume_attempt_id": attempt_id,
                "provider": self.provider,
                "provider_thread_id": self.provider_thread_id,
                "device_id": self.device_id,
                "cwd": "/workspace/different" if mutate_cwd else self.cwd,
                "owner_id": self.owner_id,
                "started_at": self.now,
                "expires_at": self.now + timedelta(minutes=5),
                "launch_actor": "human_ui",
                "launch_surface": "cli",
            }
        )
        assert res.get("created") is False
        assert res.get("exact_replay") is (not mutate_cwd)
        if mutate_cwd:
            assert res.get("conflict") is not None

    @rule(
        kind=st.sampled_from(["structured_question", "permission_prompt", "plan_approval"]),
        can_respond=st.booleans(),
    )
    def register_interaction(self, kind: str, can_respond: bool) -> None:
        assert self.store is not None
        self.seq += 1
        request_key = f"proptest-int-{self.session_id}-{self.seq}"
        res = self.store.register_interaction(
            interaction={
                "runtime_key": f"{self.provider}:{self.session_id}",
                "session_id": self.session_id,
                "provider": self.provider,
                "device_id": self.device_id,
                "source": f"{self.provider}_hook",
                "request_key": request_key,
                "provider_request_id": f"prov-{self.seq}",
                "reply_transport": "channel",
                "kind": kind,
                "tool_name": "Bash" if kind == "permission_prompt" else None,
                "title": "Need decision",
                "summary": "Choose next action",
                "request_payload": {},
                "can_respond": can_respond,
                "occurred_at": self.now,
                "expires_at": self.now + timedelta(minutes=10),
                "single_active": True,
            }
        )
        assert res["found_session"] is True
        interaction = res.get("interaction")
        if isinstance(interaction, dict) and interaction.get("id"):
            self.pending_interaction_keys.append(str(interaction["id"]))

    @rule(expire_due=st.booleans())
    @precondition(lambda self: bool(self.pending_interaction_keys))
    def resolve_or_expire_interaction(self, expire_due: bool) -> None:
        assert self.store is not None
        if expire_due:
            self.store.expire_due_interactions(now=self.now, session_id=self.session_id)
            return
        interaction_id = self.pending_interaction_keys.pop()
        self.store.resolve_interaction(
            session_id=self.session_id,
            interaction_id=interaction_id,
            status="answered",
            response_payload={"behavior": "allow"},
            response_text="allow",
            resolved_at=self.now,
        )

    @rule(message=st.sampled_from(["check status", "run tests", "continue work"]))
    def attempt_console_turn(self, message: str) -> None:
        assert self.store is not None
        self.seq += 1
        client_request_id = f"console-req-{self.seq}"
        res = self.store.enqueue_console_turn(
            data={
                "session_id": self.session_id,
                "owner_id": self.owner_id,
                "message": message,
                "client_request_id": client_request_id,
                "created_at": self.now,
            }
        )
        if res.get("created") is True:
            turn = res["turn"]
            assert "permission_mode" not in turn["provider_config"], (
                f"Console turn leaked permission_mode into provider_config: {turn['provider_config']}"
            )
            if turn.get("run_id"):
                run_id = str(turn["run_id"])
                assert run_id not in self.observed_ended_runs, "Console turn reused an ended run_id"
                self.all_known_run_ids.add(run_id)
            if len(self.known_console_requests) < 8:
                self.known_console_requests.append((client_request_id, message))

    @rule(index=st.integers(min_value=0, max_value=7), mutate_message=st.booleans())
    @precondition(lambda self: bool(self.known_console_requests))
    def replay_console_turn(self, index: int, mutate_message: bool) -> None:
        assert self.store is not None
        req_id, orig_message = self.known_console_requests[index % len(self.known_console_requests)]
        res = self.store.enqueue_console_turn(
            data={
                "session_id": self.session_id,
                "owner_id": self.owner_id,
                "message": f"{orig_message} mutated" if mutate_message else orig_message,
                "client_request_id": req_id,
                "created_at": self.now,
            }
        )
        if res.get("unavailable") is None:
            assert res.get("created") is False
            assert res.get("idempotency_conflict") is mutate_message
            if not mutate_message and res.get("turn"):
                assert "permission_mode" not in res["turn"]["provider_config"]

    @rule(next_state=st.sampled_from(["active", "draining", "completed", "failed", "cancelled"]))
    def advance_console_turn(self, next_state: str) -> None:
        assert self.store is not None
        turn = self._active_console_turn()
        if turn is None or not turn.run_id:
            return
        res = self.store.update_console_turn(
            data={
                "turn_id": turn.id,
                "run_id": turn.run_id,
                "session_id": self.session_id,
                "thread_id": self.thread_id,
                "provider": self.provider,
                "device_id": self.device_id,
                "owner_id": self.owner_id,
                "state": next_state,
                "updated_at": self.now,
                "error": "turn failed" if next_state == "failed" else None,
                "error_code": "provider_error" if next_state == "failed" else None,
            }
        )
        if res.get("found") and res.get("turn"):
            assert "permission_mode" not in res["turn"]["provider_config"]
        next_turn = res.get("next_turn")
        if isinstance(next_turn, dict) and next_turn.get("run_id"):
            next_run_id = str(next_turn["run_id"])
            assert next_run_id not in self.observed_ended_runs
            self.all_known_run_ids.add(next_run_id)

    @rule(
        terminal_state=st.sampled_from(["process_gone", "session_ended"]),
        target_ended_run=st.booleans(),
    )
    def end_helm_run_via_runtime(self, terminal_state: str, target_ended_run: bool) -> None:
        assert self.store is not None
        open_helm = [r for r in self._open_runs() if r.launch_origin != "console_turn"]
        if target_ended_run and self.observed_ended_runs:
            run_id = next(iter(self.observed_ended_runs))
        elif open_helm:
            run_id = str(open_helm[0].id)
        else:
            return
        self.seq += 1
        event = RuntimeEventIngest(
            runtime_key=f"{self.provider}:{self.session_id}",
            session_id=UUID(self.session_id),
            thread_id=UUID(self.thread_id),
            run_id=UUID(run_id),
            provider=self.provider,
            device_id=self.device_id,
            source=f"{self.provider}_hook",
            kind="terminal_signal",
            occurred_at=self.now,
            dedupe_key=f"term:{run_id}:{self.seq}",
            payload={
                "terminal_state": terminal_state,
                "terminal_reason": "provider_exit" if terminal_state == "process_gone" else "user_closed",
            },
        )
        self.store.apply_session_runtime(events=[event])

    @rule(
        kind=st.sampled_from(["phase_signal", "status_assertion"]),
        phase=st.sampled_from(["thinking", "running", "idle", "needs_user"]),
        target_ended_run=st.booleans(),
    )
    def emit_runtime_phase_or_assertion(self, kind: str, phase: str, target_ended_run: bool) -> None:
        assert self.store is not None
        open_runs = self._open_runs()
        if target_ended_run and self.observed_ended_runs:
            run_id = next(iter(self.observed_ended_runs))
        elif open_runs:
            run_id = str(open_runs[0].id)
        else:
            return
        self.seq += 1
        event = RuntimeEventIngest(
            runtime_key=f"{self.provider}:{self.session_id}",
            session_id=UUID(self.session_id),
            thread_id=UUID(self.thread_id),
            run_id=UUID(run_id),
            provider=self.provider,
            device_id=self.device_id,
            source=f"{self.provider}_hook",
            kind=kind,
            phase=phase if kind == "phase_signal" else None,
            tool_name="Bash" if (kind == "phase_signal" and phase == "running") else None,
            occurred_at=self.now,
            dedupe_key=f"{kind}:{run_id}:{self.seq}",
            payload={},
        )
        self.store.apply_session_runtime(events=[event])

    @rule(
        mode=st.sampled_from(["refresh_lease", "absence_snapshot", "exact_exit"]),
        lease_state=st.sampled_from(["attached", "degraded", "detached"]),
    )
    def send_machine_heartbeat(self, mode: str, lease_state: str) -> None:
        assert self.store is not None
        self.seq += 1
        # Advance 1 second so each heartbeat has a distinct received_at stamp.
        self.now = self.now + timedelta(seconds=1)
        open_before = {str(r.id) for r in self._open_runs()}
        hb = _heartbeat_payload(
            device_id=self.device_id,
            received_at=self.now,
            digest=f"digest-{self.seq}",
            seq=self.seq,
        )

        if mode == "refresh_lease":
            leases = [
                _managed_lease_payload(
                    session_id=self.session_id,
                    provider=self.provider,
                    device_id=self.device_id,
                    observed_at=self.now,
                    sequence=self.seq,
                    state=lease_state,
                )
            ]
            self.store.apply_machine_heartbeat(
                heartbeat=hb,
                managed_leases=leases,
                managed_leases_present=True,
                owner_id=self.owner_id,
            )
            # A lease heartbeat never silently reopens ended runs or creates new runs.
            open_after = {str(r.id) for r in self._open_runs()}
            assert open_after == open_before, f"Lease heartbeat altered open runs: before={open_before}, after={open_after}"
        elif mode == "absence_snapshot":
            self.store.apply_machine_heartbeat(
                heartbeat=hb,
                managed_leases=[],
                managed_leases_present=True,
                owner_id=self.owner_id,
            )
            # Contract invariant: absence heartbeat marks missing, NEVER ends an open run.
            open_after = {str(r.id) for r in self._open_runs()}
            assert open_before == open_after, f"Absence heartbeat mutated open runs: before={open_before}, after={open_after}"
        else:
            open_helm = [r for r in self._open_runs() if r.launch_origin != "console_turn"]
            if not open_helm:
                return
            run_id = str(open_helm[0].id)
            evidence = _exact_process_exit_evidence(
                session_id=self.session_id,
                run_id=run_id,
                provider=self.provider,
                observed_at=self.now,
                seq=self.seq,
            )
            self.store.apply_machine_heartbeat(
                heartbeat=hb,
                managed_leases=[],
                managed_leases_present=False,
                owner_id=self.owner_id,
                machine_evidence=evidence,
            )

    @rule(delta_seconds=st.sampled_from([15, 360, 960, 3600]))
    def advance_clock(self, delta_seconds: int) -> None:
        self.now = self.now + timedelta(seconds=delta_seconds)

    @invariant()
    def check_run_ownership_and_posture_invariants(self) -> None:
        assert self._engine is not None
        assert self.store is not None
        with Session(self._engine) as db:
            catalog = db.get(LiveSessionCatalog, self.session_id)
            thread = db.get(LiveSessionThread, self.thread_id)
            assert catalog is not None
            assert thread is not None

            # 1. Permission posture preservation: Console turns never overwrite Helm's posture.
            if self.initial_mode == "helm":
                assert str(catalog.permission_mode) == self.initial_permission_mode, (
                    f"Helm permission_mode mutated from {self.initial_permission_mode!r} to {catalog.permission_mode!r}"
                )
                assert catalog.permission_mode_source == self.initial_permission_mode_source, (
                    f"Helm permission_mode_source mutated from {self.initial_permission_mode_source!r} "
                    f"to {catalog.permission_mode_source!r}"
                )
                assert json.loads(thread.provider_config_json or "{}") == self.initial_provider_config, (
                    f"Helm thread.provider_config_json mutated from {self.initial_provider_config!r} to {thread.provider_config_json!r}"
                )

            # 2. At most one active execution owner per conversation at any instant.
            all_runs = (
                db.query(LiveSessionRun)
                .filter(LiveSessionRun.thread_id == self.thread_id)
                .order_by(LiveSessionRun.started_at.asc(), LiveSessionRun.id.asc())
                .all()
            )
            open_runs = [run for run in all_runs if run.ended_at is None]
            assert len(open_runs) <= 1, (
                f"Multiple simultaneous active runs on thread {self.thread_id}: "
                f"{[(r.id, r.launch_origin, r.started_at) for r in open_runs]}"
            )

            dispatched_turns = (
                db.query(LiveConsoleTurn)
                .filter(
                    LiveConsoleTurn.thread_id == self.thread_id,
                    LiveConsoleTurn.state.in_(("starting", "active", "draining")),
                )
                .all()
            )
            assert len(dispatched_turns) <= 1, (
                f"Multiple simultaneous dispatched Console turns: {[(t.id, t.state, t.run_id) for t in dispatched_turns]}"
            )

            if dispatched_turns:
                active_turn = dispatched_turns[0]
                assert len(open_runs) == 1, (
                    f"Dispatched Console turn {active_turn.id} (state={active_turn.state}, run_id={active_turn.run_id}) "
                    f"has open_runs={[r.id for r in open_runs]}"
                )
                assert str(open_runs[0].id) == str(active_turn.run_id), (
                    f"Active Console turn run_id={active_turn.run_id} disagrees with open run {open_runs[0].id}"
                )
                assert str(open_runs[0].launch_origin) == "console_turn"
            elif open_runs and str(open_runs[0].launch_origin) != "console_turn":
                assert len(dispatched_turns) == 0

            # Unreleased control connections may only belong to the single open run (never to an ended run).
            run_by_id = {str(r.id): r for r in all_runs}
            unreleased_conns = (
                db.query(LiveSessionConnection)
                .join(LiveSessionRun, LiveSessionRun.id == LiveSessionConnection.run_id)
                .filter(
                    LiveSessionRun.thread_id == self.thread_id,
                    LiveSessionConnection.released_at.is_(None),
                )
                .all()
            )
            unreleased_run_ids = {str(c.run_id) for c in unreleased_conns}
            assert len(unreleased_run_ids) <= 1, f"Unreleased control connections span multiple runs: {unreleased_run_ids}"
            for conn_run_id in unreleased_run_ids:
                assert run_by_id[conn_run_id].ended_at is None, f"Ended run {conn_run_id} still has an unreleased LiveSessionConnection"

            # 3. Monotonicity: an ended run never silently becomes active again without a new launch.
            for ended_run_id in self.observed_ended_runs:
                assert ended_run_id in run_by_id, f"Ended run {ended_run_id} vanished from catalog"
                assert run_by_id[ended_run_id].ended_at is not None, f"Ended run {ended_run_id} silently reopened (ended_at became None)"

            for run in all_runs:
                if run.ended_at is not None and str(run.id) not in self.observed_ended_runs:
                    self.observed_ended_runs[str(run.id)] = run.ended_at

        # 4. End-to-end projection through catalogd snapshot + session-state projector stays schema-valid and deterministic.
        shadow_snapshot = self.store.read_shadow_session_state(session_id=self.session_id, owner_id=self.owner_id)
        assert shadow_snapshot["found"] is True
        legacy_facts = shadow_snapshot["legacy_facts"]
        heads = shadow_snapshot["heads"]
        commit_seq = int(shadow_snapshot["commit_seq"])
        transcript = SessionTranscriptFacts(convergence="current", searchable=True, live_observation=True)
        host = SessionHostFacts(state="online", observed_at=self.now)
        served_1 = project_served_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=legacy_facts,
            heads=heads,
            supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
            pending_interaction=None,
            transcript=transcript,
            host=host,
            now=self.now,
        )
        served_2 = project_served_session_state_facts(
            session_id=self.session_id,
            commit_seq=commit_seq,
            catalog_facts=legacy_facts,
            heads=heads,
            supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
            pending_interaction=None,
            transcript=transcript,
            host=host,
            now=self.now,
        )
        assert served_1 == served_2
        assert served_1.activity.state in SCHEMA_ACTIVITY_STATES
        assert served_1.control.connection in SCHEMA_CONNECTION_STATES
        assert served_1.presentation.signal.state in SCHEMA_SIGNAL_STATES
        if served_1.run is not None:
            assert served_1.run.lifecycle in SCHEMA_RUN_LIFECYCLES
            if open_runs:
                assert served_1.run.lifecycle != "ended"
        if served_1.presentation.primary is not None:
            assert served_1.presentation.primary.key in SCHEMA_PRIMARY_KEYS
        if served_1.presentation.access is not None:
            assert served_1.presentation.access.key in SCHEMA_ACCESS_KEYS


TestSessionStateProjectorProptest = SessionStateProjectorMachine.TestCase
TestSessionStateProjectorProptest.settings = _PROPTEST_SETTINGS

TestCatalogdRunOwnershipProptest = CatalogdRunOwnershipMachine.TestCase
TestCatalogdRunOwnershipProptest.settings = _PROPTEST_SETTINGS


def test_same_timestamp_open_run_outranks_ended_run_with_larger_uuid(tmp_path: Path) -> None:
    """Regression test for Hypothesis counterexample: same-tick open run hidden by ended run with larger UUID.

    When a Helm launch fails and a Console turn or Helm resume opens a new run
    within the same timestamp tick, random UUID4 ordering previously allowed
    `ORDER BY started_at DESC, id DESC` to return the ended run as `latest_run`,
    making served state report `ended` and rejecting control/launch commands on
    the active run.
    """
    engine = create_catalog_engine(tmp_path / "catalog-same-tick.db")
    try:
        initialize_catalog_schema(engine)
        owner_id = 7
        with Session(engine) as db:
            db.add(LiveUser(id=owner_id, email="owner@example.com", is_active=True))
            db.commit()

        store = CatalogStore(engine)
        now = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)
        session_id = str(uuid4())
        provider_thread_id = f"claude-native-{uuid4().hex[:12]}"

        created = store.create_local_launch(
            launch={
                "owner_id": owner_id,
                "git_repo": "cipher982/longhouse",
                "git_branch": "main",
                "started_at": now,
                "expires_at": now + timedelta(minutes=5),
                "plan": {
                    "session_id": session_id,
                    "provider": "claude",
                    "provider_session_id": provider_thread_id,
                    "device_id": "cinder",
                    "cwd": "/workspace/longhouse",
                    "project": "longhouse",
                    "display_name": "Helm session",
                    "managed_session_name": "claude-helm-1",
                    "permission_mode": "provider_local",
                    "launch_actor": "human_ui",
                    "launch_surface": "cli",
                    "managed_transport": "claude_channel",
                    "attach_command": f"longhouse claude --resume {provider_thread_id}",
                    "provider_config": {"permission_mode": "provider_local"},
                },
            }
        )
        assert created["created"] is True
        ended_run_id = str(created["run_id"])

        failed = store.finish_local_launch(
            outcome={
                "session_id": session_id,
                "run_id": ended_run_id,
                "owner_id": owner_id,
                "device_id": "cinder",
                "state": "failed",
                "error_code": "launch_boom",
                "error_message": "launch failed",
                "observed_at": now,
            }
        )
        assert failed["found"] is True

        # Force the ended run to have the lexicographically largest UUID so the
        # next open run at the identical timestamp is guaranteed to have id < ended_run.id.
        largest_run_id = "ffffffff-ffff-4fff-8fff-ffffffffffff"
        with Session(engine) as db:
            ended_run = db.get(LiveSessionRun, ended_run_id)
            assert ended_run is not None
            thread_id = str(ended_run.thread_id)
            db.add(
                LiveSessionRun(
                    id=largest_run_id,
                    thread_id=thread_id,
                    provider="claude",
                    host_id="cinder",
                    cwd="/workspace/longhouse",
                    launch_origin="longhouse_spawned",
                    started_at=now,
                    ended_at=now,
                    exit_status="launch_boom",
                )
            )
            db.commit()

        # Open a Console turn at the exact same timestamp `now`.
        enqueued = store.enqueue_console_turn(
            data={
                "session_id": session_id,
                "owner_id": owner_id,
                "message": "continue work",
                "client_request_id": "same-tick-console-1",
                "created_at": now,
            }
        )
        assert enqueued["created"] is True
        active_run_id = str(enqueued["turn"]["run_id"])
        assert active_run_id < largest_run_id

        # 1. Catalog snapshot + served projection must select the open run, never the ended one.
        shadow = store.read_shadow_session_state(session_id=session_id, owner_id=owner_id)
        assert shadow["found"] is True
        assert shadow["legacy_facts"]["latest_run"]["id"] == active_run_id
        served = project_served_session_state_facts(
            session_id=session_id,
            commit_seq=int(shadow["commit_seq"]),
            catalog_facts=shadow["legacy_facts"],
            heads=shadow["heads"],
            supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="current", searchable=True, live_observation=True),
            host=SessionHostFacts(state="online", observed_at=now),
            now=now,
        )
        assert served.run is not None
        assert served.run.id == active_run_id
        assert served.run.lifecycle != "ended"

        # 2. Control command block check must not report `run_ended` while an open run is active.
        with Session(engine) as db:
            assert live_control_command_block_reason(db, session_id=session_id) is None

        # 3. Completing the Console turn and resuming in Helm at the same timestamp must also
        #    allow `finish_local_launch` on the new Helm run even when its UUID < largest_run_id.
        store.update_console_turn(
            data={
                "turn_id": enqueued["turn"]["turn_id"],
                "run_id": active_run_id,
                "session_id": session_id,
                "thread_id": thread_id,
                "provider": "claude",
                "device_id": "cinder",
                "owner_id": owner_id,
                "state": "completed",
                "updated_at": now,
                "error": None,
                "error_code": None,
            }
        )
        resumed = store.resume_local_launch(
            resume={
                "session_id": session_id,
                "resume_attempt_id": "same-tick-resume-1",
                "provider": "claude",
                "provider_thread_id": provider_thread_id,
                "device_id": "cinder",
                "cwd": "/workspace/longhouse",
                "owner_id": owner_id,
                "started_at": now,
                "expires_at": now + timedelta(minutes=5),
                "launch_actor": "human_ui",
                "launch_surface": "cli",
            }
        )
        assert resumed["created"] is True
        resumed_run_id = str(resumed["run_id"])
        assert resumed_run_id < largest_run_id
        finished = store.finish_local_launch(
            outcome={
                "session_id": session_id,
                "run_id": resumed_run_id,
                "owner_id": owner_id,
                "device_id": "cinder",
                "state": "adopted",
                "error_code": None,
                "error_message": None,
                "observed_at": now,
            }
        )
        assert finished["found"] is True
        assert finished["idempotency_conflict"] is False
    finally:
        engine.dispose()


def test_newer_ended_run_outranks_older_orphaned_open_run(tmp_path: Path) -> None:
    """An older orphaned open run must never outrank a newer run that started and ended later."""
    from zerg.services.live_control_catalog import load_live_control_session

    engine = create_catalog_engine(tmp_path / "catalog-orphaned-open.db")
    try:
        initialize_catalog_schema(engine)
        owner_id = 7
        with Session(engine) as db:
            db.add(LiveUser(id=owner_id, email="owner@example.com", is_active=True))
            db.commit()

        store = CatalogStore(engine)
        t_old = datetime(2026, 7, 18, 10, 0, tzinfo=UTC)
        t_new = datetime(2026, 7, 18, 12, 0, tzinfo=UTC)
        session_id = str(uuid4())
        provider_thread_id = f"claude-native-{uuid4().hex[:12]}"

        created = store.create_local_launch(
            launch={
                "owner_id": owner_id,
                "git_repo": "cipher982/longhouse",
                "git_branch": "main",
                "started_at": t_old,
                "expires_at": t_old + timedelta(minutes=5),
                "plan": {
                    "session_id": session_id,
                    "provider": "claude",
                    "provider_session_id": provider_thread_id,
                    "device_id": "cinder",
                    "cwd": "/workspace/longhouse",
                    "project": "longhouse",
                    "display_name": "Helm session",
                    "managed_session_name": "claude-helm-1",
                    "permission_mode": "provider_local",
                    "launch_actor": "human_ui",
                    "launch_surface": "cli",
                    "managed_transport": "claude_channel",
                    "attach_command": f"longhouse claude --resume {provider_thread_id}",
                    "provider_config": {"permission_mode": "provider_local"},
                },
            }
        )
        assert created["created"] is True
        old_run_id = str(created["run_id"])
        newer_ended_run_id = "00000000-0000-4000-8000-000000000001"
        orphan_large_uuid_run_id = "ffffffff-ffff-4fff-8fff-ffffffffffff"

        with Session(engine) as db:
            old_run = db.get(LiveSessionRun, old_run_id)
            assert old_run is not None
            thread_id = str(old_run.thread_id)
            # Mark the initial run ended and insert an ancient orphaned open run with a larger UUID
            # plus a newer ended run with a smaller UUID.
            old_run.ended_at = t_old + timedelta(seconds=1)
            old_run.exit_status = "user_closed"
            db.add(
                LiveSessionRun(
                    id=orphan_large_uuid_run_id,
                    thread_id=thread_id,
                    provider="claude",
                    host_id="cinder",
                    cwd="/workspace/longhouse",
                    launch_origin="longhouse_spawned",
                    started_at=t_old + timedelta(seconds=5),
                    ended_at=None,
                )
            )
            db.add(
                LiveSessionRun(
                    id=newer_ended_run_id,
                    thread_id=thread_id,
                    provider="claude",
                    host_id="cinder",
                    cwd="/workspace/longhouse",
                    launch_origin="longhouse_continued",
                    started_at=t_new,
                    ended_at=t_new + timedelta(seconds=30),
                    exit_status="user_closed",
                )
            )
            db.commit()

        # 1. Snapshot + served state must pick the newer ended run, never the older orphaned open run.
        shadow = store.read_shadow_session_state(session_id=session_id, owner_id=owner_id)
        assert shadow["found"] is True
        assert shadow["legacy_facts"]["latest_run"]["id"] == newer_ended_run_id
        served = project_served_session_state_facts(
            session_id=session_id,
            commit_seq=int(shadow["commit_seq"]),
            catalog_facts=shadow["legacy_facts"],
            heads=shadow["heads"],
            supported_operations={"send_input", "interrupt", "terminate", "reattach", "resume"},
            pending_interaction=None,
            transcript=SessionTranscriptFacts(convergence="current", searchable=True, live_observation=True),
            host=SessionHostFacts(state="online", observed_at=t_new + timedelta(minutes=1)),
            now=t_new + timedelta(minutes=1),
        )
        assert served.run is not None
        assert served.run.id == newer_ended_run_id
        assert served.run.lifecycle == "ended"

        # 2. Control routing and command block check must both observe the newer ended run.
        with Session(engine) as db:
            live_ctrl = load_live_control_session(db, session_id)
            assert live_ctrl is not None
            assert live_ctrl.command_family == "console_turn"
            assert live_control_command_block_reason(db, session_id=session_id) == "run_ended"
    finally:
        engine.dispose()
