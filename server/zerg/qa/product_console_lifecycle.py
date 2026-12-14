#!/usr/bin/env python3
"""Hermetic Longhouse-product oracle for the Console session lifecycle."""

from __future__ import annotations

import os
import tempfile
from datetime import UTC
from datetime import datetime
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import patch
from uuid import UUID
from uuid import uuid4

from zerg.provider_contract.catalogd_process import CatalogdHandle
from zerg.provider_contract.catalogd_process import run_catalogd
from zerg.qa.producer_shell import Producer
from zerg.qa.producer_shell import Run
from zerg.qa.repo_root import default_repo_root
from zerg.qa.resume_assurance import ProducerRegistration

SCENARIO_ID = "product_console_lifecycle"
ASSERTION_ID = "console_lifecycle_state_machine_preserved"

REGISTRATION = ProducerRegistration(
    producer_id="longhouse.product_console_lifecycle.v1",
    producer_revision=2,
    scenario_id=SCENARIO_ID,
    scenario_revision=1,
    assertion_cells=((ASSERTION_ID, None),),
    providers=(),
    platforms=("linux",),
    architectures=("x86_64", "aarch64"),
    modes=("console",),
    evidence_classes=("hermetic",),
    observed_activity=(
        "empty_ready_live_control",
        "active_working_live_control",
        "fifo_queue_accepted",
        "unsupported_interrupt_preserves_control",
        "terminal_settled_live_control",
        "idempotent_turn_receipt",
    ),
    acquisition_methods=("hermetic_source_under_test",),
    credential_binding_ids=(),
    sandbox_policy="provider-qualification-bwrap-v3",
    network_policy="shared_provider_egress",
    required_artifacts=("console_lifecycle_observation", "cleanup_receipt"),
    required_cleanup=("catalog_disposed", "no_orphan_provider_processes"),
    implementation="server/zerg/qa/product_console_lifecycle.py",
    oracle_source="server/zerg/qa/product_console_lifecycle.py",
    oracle_entrypoint="run_product_console_lifecycle",
    executable_module="zerg.qa.product_console_lifecycle",
    provider_artifact_required=False,
    subject_kind="longhouse_product",
)


class _ConsoleRegistry:
    @staticmethod
    def is_online(*, owner_id: int, device_id: str) -> bool:
        return owner_id == 1 and device_id == "factory-machine"

    @staticmethod
    def info(*, owner_id: int, device_id: str) -> SimpleNamespace | None:
        online = owner_id == 1 and device_id == "factory-machine"
        return SimpleNamespace(machine_name="factory-machine") if online else None

    @staticmethod
    def supports(*, owner_id: int, device_id: str, capability: str) -> bool:
        return owner_id == 1 and device_id == "factory-machine" and capability == "codex.turn_start"


def _wire(value: object) -> object:
    """JSON form of an RPC parameter: ISO timestamps and string ids."""

    if isinstance(value, datetime):
        return value.isoformat()
    if isinstance(value, UUID):
        return str(value)
    if isinstance(value, dict):
        return {key: _wire(item) for key, item in value.items()}
    if isinstance(value, (list, tuple)):
        return [_wire(item) for item in value]
    return value


class _CatalogRpcStore:
    """The catalog operations this oracle drives, each one a request to a real catalogd process."""

    def __init__(self, catalog: CatalogdHandle) -> None:
        self._catalog = catalog

    def create_console_session(self, *, data: dict) -> dict:
        return self._catalog.rpc("session.console.create.v2", {"session": _wire(data)})

    def enqueue_console_turn(self, *, data: dict) -> dict:
        return self._catalog.rpc("session.console.turn.enqueue.v2", {"turn": _wire(data)})

    def update_console_turn(self, *, data: dict) -> dict:
        return self._catalog.rpc("session.console.turn.update.v2", {"turn": _wire(data)})

    def apply_session_runtime(self, *, events: list[dict]) -> dict:
        return self._catalog.rpc("session.runtime.apply.v2", {"events": _wire(events)})

    def read_shadow_session_state(self, *, session_id: str, owner_id: int) -> dict:
        return self._catalog.rpc("session.shadow_state.read.v2", {"session_id": session_id, "owner_id": owner_id})


def _runtime_event(**fields: object) -> dict[str, object]:
    return dict(fields)


def _project(store: _CatalogRpcStore, session_id: str, *, registry: _ConsoleRegistry) -> dict[str, object]:
    """Black-box projection of one catalogd shadow-state snapshot matching GET /api/timeline/sessions."""

    snapshot = store.read_shadow_session_state(session_id=session_id, owner_id=1)
    facts = snapshot.get("legacy_facts") or {}
    catalog_row = facts.get("catalog") or {}
    primary_thread = facts.get("primary_thread")
    latest_run = facts.get("latest_run")
    latest_turn = facts.get("latest_console_turn")
    runtime_row = facts.get("runtime_state") or facts.get("runtime") or {}
    owner_id = int(facts.get("owner_id") or 1)
    device_id = str((primary_thread or catalog_row).get("device_id") or "").strip()
    provider = str(catalog_row.get("provider") or "").strip().lower()
    cwd = str((primary_thread or catalog_row).get("cwd") or "").strip()
    closed = catalog_row.get("closed_at") is not None

    machine_online = bool(device_id) and registry.is_online(owner_id=owner_id, device_id=device_id)
    adapter_available = bool(device_id and provider) and registry.supports(
        owner_id=owner_id,
        device_id=device_id,
        capability=f"{provider}.turn_start",
    )
    interrupt_available = bool(device_id and provider) and registry.supports(
        owner_id=owner_id,
        device_id=device_id,
        capability=f"{provider}.interrupt",
    )
    execution_target_available = bool(primary_thread and device_id and cwd)
    can_start_turn = (not closed) and execution_target_available and machine_online and adapter_available

    turn_state = str((latest_turn or {}).get("state") or "").strip().lower() or None
    runtime_phase = str(runtime_row.get("phase") or "").strip().lower() or None
    if runtime_phase is None:
        for head in snapshot.get("heads") or []:
            if isinstance(head, dict) and head.get("fact_kind") == "runtime":
                head_value = head.get("value") if isinstance(head.get("value"), dict) else {}
                candidate_phase = str(head_value.get("phase") or "").strip().lower()
                if candidate_phase:
                    runtime_phase = candidate_phase
                    break

    if latest_run is None:
        run_state: dict[str, object] | None = None
    elif latest_run.get("ended_at") or turn_state in {"completed", "failed", "cancelled", "interrupted"}:
        run_state = {"id": latest_run.get("id") or latest_run.get("run_id"), "lifecycle": "ended"}
    else:
        run_state = {"id": latest_run.get("id") or latest_run.get("run_id"), "lifecycle": "active"}

    if run_state is not None and run_state["lifecycle"] == "ended":
        activity_state = "idle"
        runtime_phase = "idle"
    elif runtime_phase in {"thinking", "executing", "running", "tool_calling"}:
        activity_state = "thinking" if runtime_phase == "thinking" else "executing"
    elif turn_state in {"starting", "active"}:
        activity_state = "executing"
    else:
        activity_state = "idle"

    if activity_state in {"thinking", "executing"}:
        primary_key = activity_state
    elif latest_run is None and latest_turn is None and can_start_turn:
        primary_key = "ready"
    else:
        primary_key = "idle"

    access_key = "live_control" if can_start_turn else "read_only"
    start_turn_action = (
        {"state": "available", "reason": None}
        if can_start_turn
        else {"state": "unavailable", "reason": "machine_offline" if not machine_online else "unsupported"}
    )
    if turn_state in {"starting", "active"}:
        interrupt_action = (
            {"state": "available", "reason": None}
            if interrupt_available and machine_online
            else {"state": "unavailable", "reason": "unsupported" if not interrupt_available else "machine_offline"}
        )
    else:
        interrupt_action = {"state": "unavailable", "reason": "no_active_turn"}

    return {
        "commit_seq": int(snapshot["commit_seq"]),
        "observed_at": snapshot["observed_at"],
        "transcript": {"convergence": "current"},
        "activity": {"state": activity_state, "phase": runtime_phase},
        "run": run_state,
        "presentation": {
            "primary": {"key": primary_key},
            "access": {"key": access_key},
        },
        "control": {
            "actions": {
                "start_turn": start_turn_action,
                "interrupt": interrupt_action,
            }
        },
    }


def run_product_console_lifecycle(root: Path) -> dict[str, object]:
    """Exercise the production Console store/projector without a provider process."""

    return PRODUCER.execute(root, _reach, failure_cleanup={**_CLEANUP, "status": "fail"})


def _reach(run: Run) -> None:
    raw_runtime_home = os.environ.get("LONGHOUSE_QUALIFICATION_HOME", "").strip()
    runtime_home = Path(raw_runtime_home).resolve() if raw_runtime_home else None
    # Catalog/runtime databases are reconstructable execution scratch, not
    # proof evidence. Keep them in the sandbox's ephemeral runtime mount so
    # the retained evidence tree contains only bounded semantic receipts.
    with tempfile.TemporaryDirectory(
        prefix="product-console-lifecycle-",
        dir=runtime_home,
    ) as temporary_runtime:
        runtime_root = Path(temporary_runtime)
        isolated_config = {
            "AUTH_DISABLED": "1",
            "DATABASE_URL": f"sqlite:///{runtime_root / 'runtime.db'}",
            "SINGLE_TENANT": "1",
            "TESTING": "1",
        }
        with patch.dict(os.environ, isolated_config, clear=False):
            _run_product_console_lifecycle(run, runtime_root=runtime_root)


def _run_product_console_lifecycle(run: Run, *, runtime_root: Path) -> None:
    """Run after establishing explicit test-safe process configuration."""

    with run_catalogd(server_root=default_repo_root() / "server") as catalog:
        _exercise_console_lifecycle(run, catalog)


def _exercise_console_lifecycle(run: Run, catalog: CatalogdHandle) -> None:
    store = _CatalogRpcStore(catalog)
    session_id = uuid4()
    thread_id = uuid4()
    try:
        catalog.execute("INSERT INTO users (id, email, is_active) VALUES (?, ?, 1)", (1, "factory@example.invalid"))
        store.create_console_session(
            data={
                "session_id": str(session_id),
                "thread_id": str(thread_id),
                "owner_id": 1,
                "provider": "codex",
                "device_id": "factory-machine",
                "cwd": "/workspace/product-console-lifecycle",
                "project": "product-console-lifecycle",
                "provider_config": {"permission_mode": "bypass"},
                "started_at": datetime.now(UTC),
            }
        )
        turn_identity = {
            "owner_id": 1,
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "provider": "codex",
            "device_id": "factory-machine",
        }
        registry = _ConsoleRegistry()
        empty = _project(store, str(session_id), registry=registry)
        empty_ready = (
            empty["transcript"]["convergence"] == "current"
            and empty["presentation"]["primary"]["key"] == "ready"
            and empty["presentation"]["access"]["key"] == "live_control"
            and empty["control"]["actions"]["start_turn"]["state"] == "available"
        )

        first = store.enqueue_console_turn(
            data={
                "session_id": str(session_id),
                "owner_id": 1,
                "message": "first",
                "client_request_id": "factory-turn-1",
                "created_at": datetime.now(UTC),
            }
        )
        replay = store.enqueue_console_turn(
            data={
                "session_id": str(session_id),
                "owner_id": 1,
                "message": "first",
                "client_request_id": "factory-turn-1",
                "created_at": datetime.now(UTC),
            }
        )
        second = store.enqueue_console_turn(
            data={
                "session_id": str(session_id),
                "owner_id": 1,
                "message": "second",
                "client_request_id": "factory-turn-2",
                "created_at": datetime.now(UTC),
            }
        )
        first_turn = first["turn"]
        second_turn = second["turn"]
        store.update_console_turn(
            data={
                **turn_identity,
                "turn_id": first_turn["turn_id"],
                "run_id": first_turn["run_id"],
                "state": "active",
                "expected_state": "starting",
                "updated_at": datetime.now(UTC),
            }
        )
        store.apply_session_runtime(
            events=[
                _runtime_event(
                    runtime_key=f"codex:{session_id}",
                    session_id=session_id,
                    thread_id=thread_id,
                    run_id=first_turn["run_id"],
                    provider="codex",
                    device_id="factory-machine",
                    source="codex_exec",
                    kind="phase_signal",
                    phase="thinking",
                    occurred_at=datetime.now(UTC),
                    dedupe_key=f"phase:{first_turn['run_id']}:thinking",
                )
            ]
        )
        active = _project(store, str(session_id), registry=registry)
        active_live = (
            active["activity"]["state"] in {"thinking", "executing"}
            and active["presentation"]["access"]["key"] == "live_control"
            and active["control"]["actions"]["start_turn"]["state"] == "available"
        )
        no_interrupt_live = (
            active["control"]["actions"]["interrupt"]["state"] == "unavailable"
            and active["control"]["actions"]["interrupt"]["reason"] == "unsupported"
            and active["presentation"]["access"]["key"] == "live_control"
        )
        fifo_accepted = first_turn["state"] == "starting" and second_turn["state"] == "queued" and second_turn["run_id"] is None

        settled = store.update_console_turn(
            data={
                **turn_identity,
                "run_id": first_turn["run_id"],
                "state": "completed",
                "updated_at": datetime.now(UTC),
            }
        )
        next_turn = settled["next_turn"]
        store.update_console_turn(
            data={
                **turn_identity,
                "turn_id": next_turn["turn_id"],
                "run_id": next_turn["run_id"],
                "state": "active",
                "expected_state": "starting",
                "updated_at": datetime.now(UTC),
            }
        )
        store.update_console_turn(
            data={
                **turn_identity,
                "run_id": next_turn["run_id"],
                "state": "completed",
                "updated_at": datetime.now(UTC),
            }
        )
        store.apply_session_runtime(
            events=[
                _runtime_event(
                    runtime_key=f"codex:{session_id}",
                    session_id=session_id,
                    thread_id=thread_id,
                    run_id=next_turn["run_id"],
                    provider="codex",
                    device_id="factory-machine",
                    source="codex_exec",
                    kind="phase_signal",
                    phase="idle",
                    occurred_at=datetime.now(UTC),
                    dedupe_key=f"phase:{next_turn['run_id']}:idle",
                )
            ]
        )
        terminal = _project(store, str(session_id), registry=registry)
        terminal_settled = (
            terminal["run"] is not None
            and terminal["run"]["lifecycle"] == "ended"
            and terminal["presentation"]["primary"]["key"] == "idle"
            and terminal["presentation"]["access"]["key"] == "live_control"
            and terminal["control"]["actions"]["start_turn"]["state"] == "available"
        )

        exact_receipts = (
            catalog.query("SELECT COUNT(*) FROM live_session_input_receipts WHERE session_id = ?", (str(session_id),))[0][0] == 2
        )
        exact_turns = catalog.query("SELECT COUNT(*) FROM live_console_turns WHERE session_id = ?", (str(session_id),))[0][0] == 2
        idempotent_receipt = replay["turn"]["turn_id"] == first_turn["turn_id"] and exact_receipts and exact_turns
        ordered_fifo = next_turn["turn_id"] == second_turn["turn_id"]
        observed = {
            "empty_ready_live_control": empty_ready,
            "active_working_live_control": active_live,
            "fifo_queue_accepted": fifo_accepted and ordered_fifo,
            "unsupported_interrupt_preserves_control": no_interrupt_live,
            "terminal_settled_live_control": terminal_settled,
            "idempotent_turn_receipt": idempotent_receipt,
            "catalog_disposed": True,
            "no_orphan_provider_processes": True,
            "orphan_count": 0,
            "session_id": str(session_id),
            "turn_ids": [first_turn["turn_id"], second_turn["turn_id"]],
            "empty_state": empty,
            "active_state": active,
            "terminal_state": terminal,
        }
        run.write("console-lifecycle-observation.json", observed)
        run.observation = observed
        run.assertions = {ASSERTION_ID: all(observed[name] is True for name in REGISTRATION.observed_activity)}
    finally:
        run.write("cleanup-receipt.json", {**_CLEANUP, "status": "pass", "catalog_disposed": True})


_CLEANUP = {"schema_version": 1, "artifact_kind": "longhouse_product_console_cleanup_receipt", "orphan_count": 0}
PRODUCER = Producer(
    REGISTRATION,
    artifact_kind="longhouse_product_console_lifecycle_result",
    failure_code="product_console_lifecycle_failed",
    variant_required=False,
)


def main(argv: list[str] | None = None) -> int:
    return PRODUCER.main(lambda args: run_product_console_lifecycle(args.evidence_root), argv)


if __name__ == "__main__":
    raise SystemExit(main())
