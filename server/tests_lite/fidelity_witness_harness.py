"""LiveCatalog replay harness for fidelity witness tapes.

Keeps subject imports (`zerg.storage_v2.*`, `zerg.routers.*`, `zerg.services.*`)
strictly inside `tests_lite/` so `zerg/qa/fidelity_witness.py` remains pure stdlib
under the verifier boundary contract.
"""

from __future__ import annotations

import json
import os
import tempfile
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.qa.fidelity_witness import CheckpointObservation  # noqa: E402
from zerg.qa.fidelity_witness import ReplayResult  # noqa: E402
from zerg.qa.fidelity_witness import check_checkpoint_ledger  # noqa: E402
from zerg.qa.fidelity_witness import check_universal_invariants  # noqa: E402
from zerg.qa.fidelity_witness import engine_events_to_render_dicts  # noqa: E402
from zerg.qa.fidelity_witness import resolve_engine_binary  # noqa: E402
from zerg.qa.fidelity_witness import run_engine_parse  # noqa: E402
from zerg.qa.fidelity_witness import shift_timestamp  # noqa: E402
from zerg.qa.fidelity_witness import stage_witness_session  # noqa: E402
from zerg.qa.fidelity_witness import substitute_placeholders  # noqa: E402
from zerg.qa.fidelity_witness import verify_chunk_split_equivalence  # noqa: E402
from zerg.qa.fidelity_witness import verify_precomputed_fact_parity  # noqa: E402
from zerg.routers.agents_storage_v2 import _select_provider_title  # noqa: E402
from zerg.services.session_runtime import runtime_key_for_session  # noqa: E402
from zerg.storage_v2.raw_objects import RawObjectSpec  # noqa: E402
from zerg.storage_v2.raw_objects import RawRecord  # noqa: E402
from zerg.storage_v2.raw_objects import seal_raw_object  # noqa: E402
from zerg.storage_v2.render_objects import RenderObjectSpec  # noqa: E402
from zerg.storage_v2.render_objects import RenderRecord  # noqa: E402
from zerg.storage_v2.render_objects import seal_render_object  # noqa: E402

PARSER_REVISION = "fidelity-witness-v1"


def _commit_parsed_session(
    live: Any,
    *,
    owner_id: int,
    session_id: UUID,
    thread_id: str,
    provider: str,
    device_id: str,
    project: str,
    raw_lines: Sequence[bytes],
    engine_events: Sequence[Mapping[str, Any]],
    engine_facts: Sequence[Mapping[str, Any]],
    base_now: datetime,
    is_subagent: bool = False,
    parent_session_id: UUID | None = None,
    parent_provider_session_id: str | None = None,
    parent_tool_call_id: str | None = None,
    provider_session_id: str | None = None,
    ended_at: datetime | None = None,
    summary_title: str | None = None,
) -> UUID:
    source_epoch = uuid4()
    generation_id = uuid4()
    opaque_source_id = f"witness/{provider}/{session_id}.jsonl"
    raw_records = tuple(RawRecord(source_position=idx, data=line) for idx, line in enumerate(raw_lines))
    sealed_raw = seal_raw_object(
        live.object_root,
        RawObjectSpec(
            tenant_id=live.tenant,
            provider=provider,
            machine_id=device_id,
            session_id=session_id,
            opaque_source_id=opaque_source_id,
            source_epoch=source_epoch,
            range_kind="record_ordinal",
            range_start=0,
            range_end=len(raw_records),
            records=raw_records,
        ),
    )
    render_dicts = engine_events_to_render_dicts(
        raw_lines,
        engine_events,
        thread_id=thread_id,
        base_now=base_now,
    )
    render_records = tuple(RenderRecord(**rec) for rec in render_dicts)
    sealed_render = seal_render_object(
        live.object_root,
        RenderObjectSpec(
            session_id=session_id,
            render_generation=generation_id,
            parser_revision=PARSER_REVISION,
            ordering_revision="semantic-order-v2",
            provider=provider,
            machine_id=device_id,
            opaque_source_id=opaque_source_id,
            source_epoch=source_epoch,
            source_envelope_id=sealed_raw.envelope_id,
            records=render_records,
        ),
    )
    normalized_facts = [
        {
            "kind": str(fact["kind"]),
            "at": shift_timestamp(base_now, fact.get("at")).isoformat(),
            "source_position": int(
                fact.get("source_offset") if fact.get("source_offset") is not None else fact.get("source_position") or 0
            ),
            "payload": dict(fact.get("payload") or {}),
        }
        for fact in engine_facts
        if isinstance(fact, Mapping) and fact.get("kind")
    ]
    selected = _select_provider_title(normalized_facts)
    session_facts: dict[str, Any] = {
        **live._session_facts(project=project, now=base_now),
        "ended_at": ended_at.isoformat() if ended_at is not None else None,
        "is_subagent": is_subagent,
        "provider_session_id": provider_session_id or str(session_id),
    }
    if parent_session_id is not None:
        session_facts["parent_longhouse_session_id"] = str(parent_session_id)
    if parent_provider_session_id:
        session_facts["parent_provider_session_id"] = parent_provider_session_id
    if parent_tool_call_id:
        session_facts["parent_tool_call_id"] = parent_tool_call_id

    live.rpc(
        "storage.raw_object.commit.v2",
        {
            "protocol_version": 2,
            "tenant_id": live.tenant,
            "session_id": str(session_id),
            "owner_id": str(owner_id),
            "provider": provider,
            "machine_id": device_id,
            "opaque_source_id": opaque_source_id,
            "source_epoch": str(source_epoch),
            "predecessor_source_epoch": None,
            "epoch_opened_at": base_now.isoformat(),
            "range_kind": "record_ordinal",
            "range_start": 0,
            "range_end": len(raw_records),
            "record_hashes": list(sealed_raw.record_hashes),
            "envelope_id": sealed_raw.envelope_id,
            "object_hash": sealed_raw.object_hash,
            "payload_hash": sealed_raw.payload_hash,
            "compressed_hash": sealed_raw.compressed_hash,
            "object_path": sealed_raw.object_path,
            "uncompressed_size": sealed_raw.uncompressed_size,
            "compressed_size": sealed_raw.compressed_size,
            "provenance_kind": "native",
            "render_state": "ready",
            "media_refs": [],
            "projectors": ["search-v2"],
            "render_manifest": {
                "generation_id": str(generation_id),
                "parser_revision": PARSER_REVISION,
                "ordering_revision": "semantic-order-v2",
                "object_id": sealed_render.object_id,
                "object_hash": sealed_render.object_hash,
                "payload_hash": sealed_render.payload_hash,
                "object_path": sealed_render.object_path,
                "uncompressed_size": sealed_render.uncompressed_size,
                "compressed_size": sealed_render.compressed_size,
                "event_count": sealed_render.event_count,
                "first_order_key": sealed_render.first_order_key,
                "last_order_key": sealed_render.last_order_key,
                "user_messages": sealed_render.user_messages,
                "assistant_messages": sealed_render.assistant_messages,
                "tool_calls": sealed_render.tool_calls,
                "abandoned_events": sealed_render.abandoned_events,
                "first_user_message_preview": sealed_render.first_user_message_preview,
                "last_visible_text_preview": sealed_render.last_visible_text_preview,
            },
            "session_facts": session_facts,
            "sealed_at": base_now.isoformat(),
        },
    )
    if normalized_facts:
        live.rpc(
            "session.provider_facts.insert.v2",
            {
                "session_id": str(session_id),
                "source_epoch": str(source_epoch),
                "provider_facts": normalized_facts,
            },
        )
    if selected is not None:
        live.rpc(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": selected[0],
                "completed_at": base_now.isoformat(),
                "source": selected[1],
            },
        )
    elif summary_title:
        live.rpc(
            "storage.session.title.complete.v2",
            {
                "session_id": str(session_id),
                "title": summary_title,
                "completed_at": base_now.isoformat(),
                "source": "provider",
            },
        )
    return source_epoch


def replay_witness(
    witness: Mapping[str, Any],
    *,
    live: Any,
    client: Any,
    engine_binary: Path | None = None,
    require_engine: bool = False,
    check_chunk_splits: bool = True,
    torture_duplicates: bool = False,
) -> ReplayResult:
    """Replay one witness tape end-to-end through Rust engine + LiveCatalog + HTTP routes."""
    provider = str(witness["provider"])
    scenario_id = str(witness["scenario_id"])
    cli_version = str(witness.get("cli_version") or "unknown")
    binary = engine_binary if engine_binary is not None else resolve_engine_binary()
    if require_engine and binary is None:
        raise RuntimeError("longhouse-engine binary is required but not found; build engine or set LONGHOUSE_ENGINE_BIN")

    engine_mode = "live_rust_engine" if binary is not None else "precomputed_fallback"
    result = ReplayResult(provider=provider, scenario_id=scenario_id, cli_version=cli_version, engine_mode=engine_mode)

    base_now = datetime.now(UTC).replace(microsecond=0)
    device_id = "witness-bench"
    project = f"witness-{scenario_id}"
    email = f"witness-{provider}-{uuid4().hex[:8]}@example.test"
    owner_id = live.create_user(email)
    token = live.create_device_token(owner_id=owner_id, device_id=device_id)

    session_ids: dict[str, UUID] = {}
    thread_ids: dict[str, UUID] = {}
    source_epochs: dict[str, UUID] = {}
    run_ids: dict[str, str] = {}
    replacements: dict[str, str] = {}
    session_provider_ids: dict[str, str] = {}

    for spec in witness["sessions"]:
        key = str(spec["key"])
        sid = uuid4()
        tid = uuid4()
        session_ids[key] = sid
        thread_ids[key] = tid
        session_provider_ids[key] = str(spec.get("provider_session_id") or sid)
        replacements[f"@{key}_session_id"] = str(sid)
        replacements[f"@{key}_thread_id"] = str(tid)

    parent_spec = next(spec for spec in witness["sessions"] if not spec.get("parent_key"))
    parent_key = str(parent_spec["key"])
    parent_sid = session_ids[parent_key]

    targeted_keys: set[str] = {parent_key}
    for cp in witness["checkpoints"]:
        for ev in (*(cp.get("runtime_events") or ()), *(cp.get("presence_events") or ())):
            if isinstance(ev, Mapping) and ev.get("target_session_key"):
                targeted_keys.add(str(ev["target_session_key"]))

    for spec in witness["sessions"]:
        key = str(spec["key"])
        if key not in targeted_keys:
            continue
        sid = session_ids[key]
        tid = thread_ids[key]
        created = live.rpc(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": str(sid),
                    "thread_id": str(tid),
                    "owner_id": owner_id,
                    "provider": provider,
                    "device_id": device_id,
                    "cwd": f"/workspace/{project}",
                    "started_at": (base_now - timedelta(minutes=45)).isoformat(),
                }
            },
        )
        assert created["created"] is True, created
        enqueued = live.rpc(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": str(sid),
                    "owner_id": owner_id,
                    "message": "run witness scenario",
                    "client_request_id": f"witness-{sid}",
                    "report_id": None,
                    "attachments": [],
                    "attachments_digest": None,
                    "created_at": (base_now - timedelta(minutes=45)).isoformat(),
                }
            },
        )
        run_id = str(enqueued["turn"]["run_id"])
        run_ids[key] = run_id
        if key == parent_key:
            replacements["@run_id"] = run_id
        replacements[f"@{key}_run_id"] = run_id

    with tempfile.TemporaryDirectory(prefix=f"lh-witness-{provider}-") as tmp_str:
        staging = Path(tmp_str)
        for spec in witness["sessions"]:
            key = str(spec["key"])
            sid = session_ids[key]
            tid = str(thread_ids[key])
            is_subagent = bool(spec.get("parent_key"))
            parent_ref = session_ids[str(spec["parent_key"])] if is_subagent else None

            raw_lines_str = [
                line if isinstance(line, str) else json.dumps(line, separators=(",", ":"))
                for line in substitute_placeholders(spec.get("raw_jsonl") or [], replacements, base_now=base_now)
            ]
            raw_lines_bytes = [(line + "\n").encode("utf-8") for line in raw_lines_str]
            resolved_spec = {**spec, "raw_jsonl": raw_lines_str}

            if binary is not None and spec.get("use_rust_parser", True):
                staged_path = stage_witness_session(staging, resolved_spec)
                engine_events = run_engine_parse(binary, staged_path, provider=provider, mode="events")
                engine_facts = run_engine_parse(binary, staged_path, provider=provider, mode="facts")
                if spec.get("precomputed_facts") is not None:
                    resolved_pre = substitute_placeholders(spec["precomputed_facts"], replacements, base_now=base_now)
                    result.failures.extend(
                        verify_precomputed_fact_parity(
                            session_key=key,
                            live_facts=engine_facts,
                            precomputed_facts=resolved_pre,
                        )
                    )
                if check_chunk_splits and len(raw_lines_str) >= 2:
                    chunk_failures = verify_chunk_split_equivalence(binary, staged_path, provider=provider)
                    result.chunk_split_checked = True
                    result.failures.extend(chunk_failures)
            else:
                engine_events = substitute_placeholders(spec.get("precomputed_events") or [], replacements, base_now=base_now)
                engine_facts = substitute_placeholders(spec.get("precomputed_facts") or [], replacements, base_now=base_now)

            extra_facts = substitute_placeholders(spec.get("extra_facts") or [], replacements, base_now=base_now)
            all_facts = [*engine_facts, *extra_facts]

            ended_at = shift_timestamp(base_now, spec["ended_at_offset_s"]) if spec.get("ended_at_offset_s") is not None else None
            source_epochs[key] = _commit_parsed_session(
                live,
                owner_id=owner_id,
                session_id=sid,
                thread_id=tid,
                provider=provider,
                device_id=device_id,
                project=project,
                raw_lines=raw_lines_bytes or [b"{}\n"],
                engine_events=engine_events,
                engine_facts=all_facts,
                base_now=base_now - timedelta(minutes=10),
                is_subagent=is_subagent,
                parent_session_id=parent_ref,
                parent_provider_session_id=session_provider_ids.get(str(spec["parent_key"])) if is_subagent else None,
                parent_tool_call_id=spec.get("parent_tool_call_id"),
                provider_session_id=spec.get("provider_session_id"),
                ended_at=ended_at,
                summary_title=spec.get("summary_title"),
            )

    def _post_runtime_event(raw_ev: Mapping[str, Any]) -> None:
        ev = substitute_placeholders(dict(raw_ev), replacements, base_now=base_now)
        target_key = str(ev.pop("target_session_key", parent_key))
        target_sid = session_ids[target_key]
        target_tid = thread_ids[target_key]
        target_run = run_ids.get(target_key)
        occurred = shift_timestamp(base_now, ev.pop("at_offset_s", 0))
        body = {
            "runtime_key": runtime_key_for_session(provider, str(target_sid)),
            "session_id": str(target_sid),
            "thread_id": str(target_tid),
            "run_id": target_run,
            "provider": provider,
            "device_id": device_id,
            "occurred_at": occurred.isoformat(),
            **ev,
        }
        headers = {"X-Agents-Token": token}
        attempts = 2 if torture_duplicates else 1
        for _ in range(attempts):
            resp = client.post("/agents/runtime/events/batch", json={"events": [body]}, headers=headers)
            assert resp.status_code == 200, f"runtime-events failed: {resp.status_code} {resp.text}"

    def _post_presence_event(raw_ev: Mapping[str, Any]) -> None:
        ev = substitute_placeholders(dict(raw_ev), replacements, base_now=base_now)
        target_key = str(ev.pop("target_session_key", parent_key))
        target_sid = session_ids[target_key]
        target_run = run_ids.get(target_key)
        occurred = shift_timestamp(base_now, ev.pop("at_offset_s", 0))
        body = {
            "session_id": str(target_sid),
            "provider": provider,
            "run_id": target_run,
            "occurred_at": occurred.isoformat(),
            **ev,
        }
        headers = {"X-Agents-Token": token}
        attempts = 2 if torture_duplicates else 1
        for _ in range(attempts):
            resp = client.post("/agents/presence", json=body, headers=headers)
            assert resp.status_code in {200, 204}, f"presence failed: {resp.status_code} {resp.text}"

    def _read_checkpoint() -> tuple[dict[str, Any], list[dict[str, Any]], dict[str, dict[str, Any]]]:
        client.cookies.set("longhouse_session", live.browser_cookie(owner_id=owner_id, email=email))
        ws_resp = client.get(f"/timeline/sessions/{parent_sid}/workspace")
        assert ws_resp.status_code == 200, f"workspace read failed: {ws_resp.status_code} {ws_resp.text}"
        sub_resp = client.get(f"/timeline/sessions/{parent_sid}/subagents")
        assert sub_resp.status_code == 200, f"subagents read failed: {sub_resp.status_code} {sub_resp.text}"
        sub_body = sub_resp.json()
        children = list(sub_body.get("children") or sub_body.get("subagents") or [])
        child_workspaces: dict[str, dict[str, Any]] = {}
        for child in children:
            cid = str(child.get("session_id") or "").strip()
            if not cid:
                continue
            c_resp = client.get(f"/timeline/sessions/{cid}/workspace")
            if c_resp.status_code == 200:
                child_workspaces[cid] = c_resp.json()
        return ws_resp.json(), children, child_workspaces

    for cp in witness["checkpoints"]:
        cp_name = str(cp["name"])
        for ev in cp.get("runtime_events") or []:
            _post_runtime_event(ev)
        for ev in cp.get("presence_events") or []:
            _post_presence_event(ev)
        for fact_batch in cp.get("provider_facts_batches") or []:
            resolved_batch = substitute_placeholders(fact_batch, replacements, base_now=base_now)
            target_key = str(resolved_batch.get("target_session_key", parent_key))
            live.rpc(
                "session.provider_facts.insert.v2",
                {
                    "session_id": str(session_ids[target_key]),
                    "source_epoch": str(source_epochs[target_key]),
                    "provider_facts": resolved_batch["provider_facts"],
                },
            )
        workspace, subagents, child_workspaces = _read_checkpoint()
        cp_failures = [
            *check_universal_invariants(checkpoint=cp_name, workspace=workspace, subagents=subagents),
            *check_checkpoint_ledger(
                checkpoint_spec=cp,
                workspace=workspace,
                subagents=subagents,
                child_workspaces=child_workspaces,
            ),
        ]
        result.checkpoints[cp_name] = CheckpointObservation(
            name=cp_name,
            workspace=workspace,
            subagents=subagents,
            child_workspaces=child_workspaces,
            failures=cp_failures,
        )
        result.failures.extend(cp_failures)

    if torture_duplicates and result.ok:
        result.torture_modes_passed.append("duplicate_delivery")
    return result
