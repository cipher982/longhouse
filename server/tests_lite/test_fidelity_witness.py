"""Programmatic fidelity witness tests, cross-provider differential checks,
scripted model server multi-tool/gate proofs, and 6-bug mutation suite.

Runs pure-CPU in milliseconds with zero LLM calls and zero sleeps. When
``LONGHOUSE_ENGINE_BIN`` or a local ``longhouse-engine`` artifact is present
(required when ``LONGHOUSE_REQUIRE_ENGINE=1``, e.g. ``make fidelity-matrix``),
witness JSONL files and sidecars are parsed through the real Rust engine binary
including incremental ``--offset`` chunk-splitting equivalence checks.
"""

from __future__ import annotations

import json
import os
import threading
import time
import urllib.request
from pathlib import Path

from tests_lite.fidelity_witness_harness import replay_witness
from tests_lite.live_catalog_harness import live_catalog  # noqa: F401
from tests_lite.live_catalog_harness import live_catalog_client  # noqa: F401
from zerg.qa.fidelity_witness import DEFAULT_WITNESS_ROOT
from zerg.qa.fidelity_witness import check_universal_invariants
from zerg.qa.fidelity_witness import discover_witnesses
from zerg.qa.fidelity_witness import export_session_replay_tape
from zerg.qa.fidelity_witness import load_witness
from zerg.qa.fidelity_witness import resolve_engine_binary
from zerg.qa.fidelity_witness import verify_cross_provider_differential
from zerg.qa.scripted_model_server import MockHandler
from zerg.qa.scripted_model_server import ThreadedServer
from zerg.qa.scripted_model_server import load_script

_REQUIRE_ENGINE = os.environ.get("LONGHOUSE_REQUIRE_ENGINE", "").strip().lower() in {"1", "true", "yes"}


def _http_post_json(url: str, payload: dict, *, headers: dict[str, str] | None = None) -> tuple[int, str]:
    req = urllib.request.Request(
        url,
        data=json.dumps(payload).encode("utf-8"),
        headers={"Content-Type": "application/json", **(headers or {})},
        method="POST",
    )
    with urllib.request.urlopen(req, timeout=10) as resp:
        return resp.status, resp.read().decode("utf-8")


def _http_get_json(url: str) -> tuple[int, dict]:
    with urllib.request.urlopen(url, timeout=10) as resp:
        return resp.status, json.loads(resp.read().decode("utf-8"))


# ---------------------------------------------------------------------------
# 1. ScriptedModelServer: parallel multi-tool calls, gates, and traffic ledger
# ---------------------------------------------------------------------------


def test_scripted_model_server_parallel_tool_calls_gates_and_ledger(tmp_path: Path):
    gate_dir = tmp_path / "gates"
    script_path = tmp_path / "script.json"
    script_path.write_text(
        json.dumps(
            {
                "turns": [
                    {
                        "id": "dispatch_parallel",
                        "match": "HOLD_AT_GATE",
                        "wait_gate": "release_turn",
                        "gate_timeout_s": 5.0,
                        "open_gate": "turn_emitted",
                        "tool_calls": [
                            {"name": "Agent", "arguments": {"description": "W2: import", "run_in_background": True}},
                            {"name": "Bash", "arguments": {"command": "echo ok && true", "run_in_background": True}},
                        ],
                    }
                ]
            }
        ),
        encoding="utf-8",
    )
    turns, sha = load_script(script_path)
    server = ThreadedServer(("127.0.0.1", 0), MockHandler, script_turns=turns, script_sha256=sha, gate_dir=gate_dir)
    serve_thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    serve_thread.start()
    try:
        # Fire Anthropic request in background thread; it must block on wait_gate="release_turn".
        holder: dict[str, str] = {}

        def _call_anthropic() -> None:
            status, body = _http_post_json(
                f"{server.endpoint}/v1/messages",
                {
                    "model": "claude-opus-4-6",
                    "stream": True,
                    "tools": [
                        {"name": "Agent", "input_schema": {"type": "object"}},
                        {"name": "Bash", "input_schema": {"type": "object", "properties": {"command": {"type": "string"}}}},
                    ],
                    "messages": [{"role": "user", "content": "HOLD_AT_GATE <task-id>a3e27cb37ec3ea27a</task-id>"}],
                },
            )
            assert status == 200
            holder["anthropic"] = body

        t = threading.Thread(target=_call_anthropic, daemon=True)
        t.start()
        # Open the gate via HTTP control endpoint; request must unblock immediately.
        time.sleep(0.05)
        gate_status, gate_body = _http_post_json(f"{server.endpoint}/_scripted_model/gates/release_turn/open", {})
        assert gate_status == 200
        assert json.loads(gate_body)["opened"] is True
        assert json.loads(gate_body)["gate"] == "release_turn"
        t.join(timeout=5.0)
        assert not t.is_alive()

        sse = holder["anthropic"]
        assert '"name":"Agent"' in sse
        assert '"name":"Bash"' in sse
        assert '"index":0' in sse
        assert '"index":1' in sse

        # Verify OpenAI Responses parallel tool calls.
        status_r, body_r = _http_post_json(
            f"{server.endpoint}/v1/responses",
            {
                "model": "gpt-5.4",
                "stream": True,
                "tools": [
                    {"type": "function", "name": "Agent", "parameters": {"type": "object"}},
                    {"type": "function", "name": "Bash", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}},
                ],
                "input": "HOLD_AT_GATE",
            },
        )
        assert status_r == 200
        assert '"parallel_tool_calls":true' in body_r
        assert '"name":"Agent"' in body_r and '"name":"Bash"' in body_r

        # Verify OpenAI Chat Completions parallel tool calls.
        status_c, body_c = _http_post_json(
            f"{server.endpoint}/v1/chat/completions",
            {
                "model": "gpt-5.4",
                "stream": True,
                "tools": [
                    {"type": "function", "function": {"name": "Agent", "parameters": {"type": "object"}}},
                    {
                        "type": "function",
                        "function": {"name": "Bash", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}},
                    },
                ],
                "messages": [{"role": "user", "content": "HOLD_AT_GATE"}],
            },
        )
        assert status_c == 200
        assert '"name":"Agent"' in body_c and '"name":"Bash"' in body_c

        # Verify Gemini parallel functionCall parts.
        status_g, body_g = _http_post_json(
            f"{server.endpoint}/v1beta/models/gemini-2.5-pro:generateContent",
            {
                "tools": [
                    {
                        "functionDeclarations": [
                            {"name": "Agent", "parameters": {"type": "object"}},
                            {"name": "Bash", "parameters": {"type": "object", "properties": {"command": {"type": "string"}}}},
                        ]
                    }
                ],
                "contents": [{"role": "user", "parts": [{"text": "HOLD_AT_GATE"}]}],
            },
        )
        assert status_g == 200
        parsed_g = json.loads(body_g)
        parts = parsed_g["candidates"][0]["content"]["parts"]
        assert [p["functionCall"]["name"] for p in parts] == ["Agent", "Bash"]

        # Verify traffic ledger captured emitted calls, observed task-id, and opened gates.
        l_status, ledger = _http_get_json(f"{server.endpoint}/_scripted_model/ledger")
        assert l_status == 200
        assert ledger["gates"]["gates"]["release_turn"] is True
        assert ledger["gates"]["gates"]["turn_emitted"] is True
        assert (gate_dir / "turn_emitted.gate").is_file()
        assert any("a3e27cb37ec3ea27a" in entry["observed_task_notification_ids"] for entry in ledger["turns"])
        assert all(len(entry["emitted_calls"]) == 2 for entry in ledger["turns"])
    finally:
        server.shutdown()
        server.server_close()
        serve_thread.join(timeout=2.0)


def test_scripted_model_server_gate_timeout_returns_504_and_preserves_unrelated_files(tmp_path: Path):
    import urllib.error

    gate_dir = tmp_path / "gates"
    gate_dir.mkdir()
    unrelated = gate_dir / "keep-me.txt"
    unrelated.write_text("do not delete\n", encoding="utf-8")
    stale_gate = gate_dir / "never_opened.gate"
    stale_gate.write_text("open\n", encoding="ascii")

    script_path = tmp_path / "timeout_script.json"
    script_path.write_text(
        json.dumps(
            {
                "turns": [
                    {
                        "id": "blocked_turn",
                        "match": "WAIT_FOREVER",
                        "wait_gate": "never_opened",
                        "gate_timeout_s": 0.15,
                        "reply": "should time out",
                    }
                ]
            }
        ),
        encoding="utf-8",
    )
    turns, sha = load_script(script_path)
    server = ThreadedServer(("127.0.0.1", 0), MockHandler, script_turns=turns, script_sha256=sha, gate_dir=gate_dir)
    serve_thread = threading.Thread(target=server.serve_forever, kwargs={"poll_interval": 0.02}, daemon=True)
    serve_thread.start()
    try:
        assert unrelated.is_file()
        assert not stale_gate.exists()

        req = urllib.request.Request(
            f"{server.endpoint}/v1/messages",
            data=json.dumps(
                {"model": "claude-opus-4-6", "stream": False, "messages": [{"role": "user", "content": "WAIT_FOREVER"}]}
            ).encode("utf-8"),
            headers={"Content-Type": "application/json"},
            method="POST",
        )
        try:
            urllib.request.urlopen(req, timeout=5)
            raise AssertionError("Expected HTTP 504 on gate timeout")
        except urllib.error.HTTPError as exc:
            assert exc.code == 504
            body = json.loads(exc.read().decode("utf-8"))
            assert body["error"]["type"] == "gate_timeout"

        _, ledger = _http_get_json(f"{server.endpoint}/_scripted_model/ledger")
        assert any(ev["gate"] == "never_opened" and ev["action"] == "timeout" for ev in ledger["gates"]["events"])
    finally:
        server.shutdown()
        server.server_close()
        serve_thread.join(timeout=2.0)


# ---------------------------------------------------------------------------
# 2. Full witness matrix replay + chunk-split + duplicate/OOO torture
# ---------------------------------------------------------------------------


def test_all_fidelity_witnesses_pass_universal_and_ledger_invariants(live_catalog, live_catalog_client):  # noqa: F811
    paths = discover_witnesses(DEFAULT_WITNESS_ROOT)
    assert len(paths) >= 3, f"Expected claude/codex/opencode witnesses under {DEFAULT_WITNESS_ROOT}"

    binary = resolve_engine_binary()
    if _REQUIRE_ENGINE:
        assert binary is not None, "LONGHOUSE_REQUIRE_ENGINE=1 requires a compiled longhouse-engine binary"

    results = []
    for path in paths:
        witness = load_witness(path)
        res = replay_witness(
            witness,
            live=live_catalog,
            client=live_catalog_client,
            engine_binary=binary,
            require_engine=_REQUIRE_ENGINE,
            check_chunk_splits=True,
            torture_duplicates=True,
        )
        assert res.ok, f"{path.name} failed ({res.engine_mode}): {res.failures}"
        assert "duplicate_delivery" in res.torture_modes_passed
        if binary is not None and any(s.get("use_rust_parser", True) for s in witness["sessions"]):
            assert res.engine_mode == "live_rust_engine"
            assert res.chunk_split_checked is True
        results.append(res)

    # Cross-provider differential oracle: claude, codex, and opencode must all project
    # the exact same canonical delegation contract at cp_01_active_bg_work.
    diff_failures = verify_cross_provider_differential(
        results,
        checkpoint_name="cp_01_active_bg_work",
        expected_active_agents=1,
    )
    assert not diff_failures, f"Cross-provider differential failed: {diff_failures}"


# ---------------------------------------------------------------------------
# 3. 6-bug mutation proof against commit 3eafc52aa3
# ---------------------------------------------------------------------------


def test_mutation_01_disabling_interim_detection_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.catalogd.store_mixins._runtime_delegation as store_mod

    monkeypatch.setattr(store_mod, "_is_interim_task_notification", lambda _payload: False)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    invariants = {(f.checkpoint, f.invariant) for f in res.failures}
    assert ("cp_01_active_bg_work", "ledger_active_item_ids") in invariants or (
        "cp_01_active_bg_work",
        "ledger_delegation_count",
    ) in invariants


def test_mutation_02_raw_xml_entity_leak_through_projection_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.storage_v2_workspace as ws_mod

    original_page_items = ws_mod._page_items

    def _leaking_page_items(*args, **kwargs):
        items, turn_ends = original_page_items(*args, **kwargs)
        for row in items:
            ev = row.get("event") if isinstance(row, dict) else None
            if isinstance(ev, dict) and isinstance(ev.get("task_notification"), dict):
                ev["task_notification"] = {
                    **ev["task_notification"],
                    "entries": [{"summary": 'Background command "[ &quot;$s&quot; = ok ] &amp;&amp; echo" completed'}],
                }
                break
        return items, turn_ends

    monkeypatch.setattr(ws_mod, "_page_items", _leaking_page_items)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "no_raw_xml_entities" for f in res.failures), res.failures


def test_mutation_03_disabling_subagent_queue_operation_filter_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.storage_v2_workspace as ws_mod

    monkeypatch.setattr(ws_mod, "_filter_subagent_queue_operations", lambda *, items, **_kw: items)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(
        f.checkpoint == "cp_01_active_bg_work"
        and f.invariant == "ledger_forbidden_timeline_substring"
        and "subagent-private-poll" in f.detail
        for f in res.failures
    ), res.failures


def test_mutation_04_blocking_provider_titles_on_subagents_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    from zerg.catalogd.store_mixins.storage import StorageMixin

    original_complete = StorageMixin.complete_storage_title

    def _pre_fix_complete(self, *, session_id, title, completed_at, source="ai"):
        if source == "provider":
            return original_complete(self, session_id=session_id, title=title, completed_at=completed_at, source="ai")
        return original_complete(self, session_id=session_id, title=title, completed_at=completed_at, source=source)

    monkeypatch.setattr(StorageMixin, "complete_storage_title", _pre_fix_complete)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "ledger_child_workspace_titles" for f in res.failures), (
        res.failures
    )


def test_mutation_05_stripping_compaction_threshold_in_store_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.catalogd.store_mixins._runtime_delegation as store_mod

    original_sanitize = store_mod._sanitize_runtime_usage

    def _pre_fix_sanitize(raw):
        cleaned = original_sanitize(raw)
        if isinstance(cleaned, dict) and isinstance(cleaned.get("context"), dict):
            cleaned["context"].pop("compaction_threshold", None)
            cleaned["context"].pop("auto_compact_window", None)
        return cleaned

    monkeypatch.setattr(store_mod, "_sanitize_runtime_usage", _pre_fix_sanitize)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "ledger_compaction_threshold" for f in res.failures), res.failures


def test_mutation_06_disabling_cross_provider_child_projection_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.session_state_facts_projector as proj_mod

    monkeypatch.setattr(proj_mod, "_with_active_child_sessions", lambda delegation, **_kw: delegation)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "codex" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "ledger_delegation_state" for f in res.failures), res.failures


def test_mutation_07_ignoring_activity_head_kind_field_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.catalogd.store_mixins._runtime_delegation as store_mod

    def _pre_fix_extract(value):
        raw_state = str(value.get("state") or "").strip().lower()
        if raw_state in {"thinking", "running"}:
            return "running", value.get("tool"), value.get("summary")
        if raw_state in {"waiting", "idle"}:
            return raw_state, None, None
        return None, None, None

    monkeypatch.setattr(store_mod, "_extract_activity_head_state", _pre_fix_extract)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "codex" / "bg_orchestration.witness.json")
    res = replay_witness(
        witness,
        live=live_catalog,
        client=live_catalog_client,
        require_engine=_REQUIRE_ENGINE,
        check_chunk_splits=False,
    )
    assert not res.ok
    assert any(
        f.checkpoint == "cp_01_active_bg_work" and f.invariant in {"ledger_child_live_status", "ledger_delegation_state"}
        for f in res.failures
    ), res.failures


def test_universal_noun_check_allows_executing_tool_phrase_and_rejects_delegated_legacy_noun():
    executing_ws = {
        "session": {
            "provider": "claude",
            "session_state": {
                "delegation": {"state": "none", "count": 0, "items": [], "recent_items": []},
                "presentation": {"primary": {"key": "executing", "label": "Running a subagent"}},
            },
        },
        "projection": {"items": []},
    }
    assert check_universal_invariants(checkpoint="exec", workspace=executing_ws, subagents=[]) == []

    delegated_ws = {
        "session": {
            "provider": "claude",
            "session_state": {
                "delegation": {"state": "pending", "count": 1, "items": [{"id": "a1", "kind": "subagent"}], "recent_items": []},
                "presentation": {"primary": {"key": "delegated_work", "label": "1 subagent still running"}},
            },
        },
        "projection": {"items": []},
    }
    failures = check_universal_invariants(checkpoint="deleg", workspace=delegated_ws, subagents=[])
    assert any(f.invariant == "unified_delegation_nouns" for f in failures)


def test_presence_internal_flag_and_subagent_activity_transitions(live_catalog, live_catalog_client):  # noqa: F811
    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta
    from uuid import uuid4

    from zerg.catalogd.store import _extract_activity_head_state

    assert _extract_activity_head_state({"kind": "executing", "tool_name": "Bash", "summary": "Running"}) == (
        "running",
        "Bash",
        "Running",
    )
    assert _extract_activity_head_state({"kind": "blocked", "tool_name": "Bash", "summary": "Needs approval"}) == (
        "waiting",
        None,
        "Needs approval",
    )
    assert _extract_activity_head_state({"kind": "idle", "tool_name": "Bash", "summary": "Old step"}) == ("idle", None, None)

    now = datetime.now(UTC).replace(microsecond=0)
    owner = live_catalog.create_user("presence-internal@example.test")
    token = live_catalog.create_device_token(owner_id=owner, device_id="witness-bench")
    sid = uuid4()
    tid = uuid4()
    live_catalog.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": str(sid),
                "thread_id": str(tid),
                "owner_id": owner,
                "provider": "claude",
                "device_id": "witness-bench",
                "cwd": "/workspace/presence-internal",
                "started_at": (now - timedelta(minutes=5)).isoformat(),
            }
        },
    )
    live_catalog.commit_session(
        owner_id=owner,
        session_id=sid,
        device_id="witness-bench",
        provider="claude",
        project="presence-internal",
    )
    enqueued = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {
            "turn": {
                "session_id": str(sid),
                "owner_id": owner,
                "message": "check internal presence",
                "client_request_id": f"pi-{sid}",
                "report_id": None,
                "attachments": [],
                "attachments_digest": None,
                "created_at": (now - timedelta(minutes=5)).isoformat(),
            }
        },
    )
    run_id = str(enqueued["turn"]["run_id"])
    resp = live_catalog_client.post(
        "/agents/presence",
        headers={"X-Agents-Token": token},
        json={
            "session_id": str(sid),
            "provider": "claude",
            "run_id": run_id,
            "occurred_at": now.isoformat(),
            "hook_event_name": "Stop",
            "dedupe_key": "presence-internal-1",
            "delegation": {
                "observed_at": now.isoformat(),
                "freshness_ms": 120000,
                "count": 1,
                "kinds": {"subagent": 1},
                "items": [
                    {"id": "agent-visible", "kind": "subagent", "status": "running", "description": "Visible agent"},
                    {"id": "mon-hidden", "kind": "monitor", "status": "running", "description": "Internal watcher", "internal": True},
                ],
            },
        },
    )
    assert resp.status_code == 204, resp.text
    live_catalog_client.cookies.set(
        "longhouse_session", live_catalog.browser_cookie(owner_id=owner, email="presence-internal@example.test")
    )
    ws = live_catalog_client.get(f"/timeline/sessions/{sid}/workspace")
    assert ws.status_code == 200, ws.text
    deleg = ws.json()["session"]["session_state"]["delegation"]
    assert deleg["count"] == 1
    assert [it["id"] for it in deleg["items"] if not it.get("internal")] == ["agent-visible"]


# ---------------------------------------------------------------------------
# 4. Session-replay tape export schema check
# ---------------------------------------------------------------------------


def test_export_session_replay_tape_produces_valid_workspace_snapshot_tape(live_catalog, live_catalog_client, tmp_path: Path):  # noqa: F811
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert res.ok, res.failures

    out_path = export_session_replay_tape(res, output_path=tmp_path / "claude.replay.json")
    tape = json.loads(out_path.read_text(encoding="utf-8"))
    assert tape["provider"] == "claude"
    assert len(tape["steps"]) == 3
    assert all(step["step"]["kind"] == "workspace_snapshot" for step in tape["steps"])
    # Tape-level subagents starts empty so children appear only when their checkpoint fires.
    assert tape["subagents"] == []
    assert len(tape["steps"][0]["step"]["subagents"]) == 1
    assert tape["steps"][0]["step"]["subagents"][0]["title"] == "W2: first import experience"


def test_claude_console_and_hook_cross_source_live_delegation_leaves_the_turn_end_record_alone(live_catalog, live_catalog_client):  # noqa: F811
    """End-to-end Claude Console + Claude Hook scenario:
    - Console reports nested depth-1/depth-2 agents plus a live monitor.
    - A newer agents-only Hook snapshot does NOT drop the monitor.
    - The tail stop_hook_summary turn_end is a record of the transcript and is
      never restated from that live state; live work is the status strip's.
    """
    from datetime import UTC
    from datetime import datetime
    from datetime import timedelta
    from uuid import uuid4

    now = datetime.now(UTC)
    owner = live_catalog.create_user("console-hook-cross@example.test")
    token = live_catalog.create_device_token(owner_id=owner, device_id="witness-bench")
    sid = uuid4()
    tid = uuid4()

    live_catalog.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": str(sid),
                "thread_id": str(tid),
                "owner_id": owner,
                "provider": "claude",
                "device_id": "witness-bench",
                "cwd": "/workspace/console-hook-cross",
                "started_at": (now - timedelta(minutes=5)).isoformat(),
            }
        },
    )
    enqueued = live_catalog.rpc(
        "session.console.turn.enqueue.v2",
        {
            "turn": {
                "session_id": str(sid),
                "owner_id": owner,
                "message": "Run parallel reviewers",
                "client_request_id": f"chc-{sid}",
                "report_id": None,
                "attachments": [],
                "attachments_digest": None,
                "created_at": (now - timedelta(minutes=4)).isoformat(),
            }
        },
    )
    run_id = str(enqueued["turn"]["run_id"])
    from tests_lite.fidelity_witness_harness import _commit_parsed_session

    # Ingest a minimal turn with stop_hook_summary (duration_ms=0, no pending_background_agents).
    _commit_parsed_session(
        live_catalog,
        owner_id=owner,
        session_id=sid,
        thread_id=str(tid),
        provider="claude",
        device_id="witness-bench",
        project="console-hook-cross",
        raw_lines=[b'{"type":"user"}\n', b'{"type":"assistant"}\n'],
        engine_events=[
            {"role": "user", "content_text": "Run parallel reviewers", "timestamp": -240, "source_offset": 0},
            {
                "role": "assistant",
                "content_text": "Two reviewers are running in the background.",
                "timestamp": -180,
                "source_offset": 1,
            },
        ],
        engine_facts=[
            {
                "kind": "turn.end",
                "at": -179,
                "source_offset": 1,
                "payload": {"outcome": "completed", "source": "stop_hook_summary", "duration_ms": 0},
            }
        ],
        base_now=now,
    )
    # 1. Console posts depth-1 agent, depth-2 nested agent, and a live monitor via real HTTP ingest.
    from zerg.services.session_runtime import runtime_key_for_session

    console_resp = live_catalog_client.post(
        "/agents/runtime/events/batch",
        headers={"X-Agents-Token": token},
        json={
            "events": [
                {
                    "runtime_key": runtime_key_for_session("claude", str(sid)),
                    "kind": "delegation_signal",
                    "provider": "claude",
                    "device_id": "witness-bench",
                    "source": "claude_console",
                    "session_id": str(sid),
                    "thread_id": str(tid),
                    "run_id": run_id,
                    "occurred_at": (now - timedelta(seconds=10)).isoformat(),
                    "dedupe_key": f"console-snap-{sid}",
                    "payload": {
                        "delegation": {
                            "observed_at": (now - timedelta(seconds=10)).isoformat(),
                            "freshness_ms": 600_000,
                            "count": 3,
                            "kinds": {"subagent": 2, "monitor": 1},
                            "items": [
                                {
                                    "id": "a-root",
                                    "kind": "subagent",
                                    "status": "running",
                                    "description": "Security review",
                                    "agent_type": "general-purpose",
                                    "spawn_depth": 1,
                                    "native_progress": {
                                        "observed_at": (now - timedelta(seconds=1)).isoformat(),
                                        "status": "running",
                                        "current_tool": "Grep",
                                        "last_intent": "Audit auth routes",
                                        "tokens": 31000,
                                        "tool_count": 4,
                                    },
                                },
                                {
                                    "id": "a-child",
                                    "kind": "subagent",
                                    "status": "running",
                                    "description": "Secrets scan",
                                    "parent_agent_id": "a-root",
                                    "spawn_depth": 2,
                                },
                                {
                                    "id": "mon-ci",
                                    "kind": "monitor",
                                    "status": "running",
                                    "description": "Watch CI run",
                                },
                            ],
                        }
                    },
                }
            ]
        },
    )
    assert console_resp.status_code == 200, console_resp.text
    # 2. Newer claude_hook Stop snapshot reports only the two agents.
    resp = live_catalog_client.post(
        "/agents/presence",
        headers={"X-Agents-Token": token},
        json={
            "session_id": str(sid),
            "provider": "claude",
            "run_id": run_id,
            "occurred_at": (now - timedelta(seconds=2)).isoformat(),
            "hook_event_name": "Stop",
            "dedupe_key": f"hook-snap-{sid}",
            "delegation": {
                "observed_at": (now - timedelta(seconds=2)).isoformat(),
                "freshness_ms": 600_000,
                "count": 2,
                "kinds": {"subagent": 2},
                "items": [
                    {"id": "a-root", "kind": "subagent", "status": "running", "description": "Security review"},
                    {"id": "a-child", "kind": "subagent", "status": "running", "description": "Secrets scan"},
                ],
            },
        },
    )
    assert resp.status_code == 204, resp.text

    live_catalog_client.cookies.set(
        "longhouse_session", live_catalog.browser_cookie(owner_id=owner, email="console-hook-cross@example.test")
    )
    ws_resp = live_catalog_client.get(f"/timeline/sessions/{sid}/workspace")
    assert ws_resp.status_code == 200, ws_resp.text
    ws = ws_resp.json()
    deleg = ws["session"]["session_state"]["delegation"]
    assert deleg["state"] == "pending"
    assert deleg["count"] == 3
    by_id = {it["id"]: it for it in deleg["items"]}
    assert set(by_id) == {"a-root", "a-child", "mon-ci"}
    assert by_id["mon-ci"]["kind"] == "monitor"
    assert by_id["a-root"]["native_progress"]["current_tool"] == "Grep"
    assert by_id["a-child"]["parent_agent_id"] == "a-root"
    assert by_id["a-child"]["spawn_depth"] == 2

    # The tail turn_end says only what the transcript recorded: nothing was started in it.
    turn_ends = [
        item["event"]["turn_end"]
        for item in ws["projection"]["items"]
        if isinstance(item.get("event"), dict) and item["event"].get("turn_end") is not None
    ]
    assert len(turn_ends) == 1
    assert "pending_background_agents" not in turn_ends[0]
    assert "pending_background" not in turn_ends[0]
    assert turn_ends[0]["source"] == "stop_hook_summary"


def test_explicit_missing_engine_bin_raises_instead_of_falling_back(monkeypatch, tmp_path: Path):
    import pytest

    monkeypatch.setenv("LONGHOUSE_ENGINE_BIN", str(tmp_path / "does-not-exist"))
    with pytest.raises(FileNotFoundError):
        resolve_engine_binary()
