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
        assert (gate_dir / "turn_emitted").is_file()
        assert any("a3e27cb37ec3ea27a" in entry["observed_task_notification_ids"] for entry in ledger["turns"])
        assert all(len(entry["emitted_calls"]) == 2 for entry in ledger["turns"])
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
    import zerg.catalogd.store as store_mod

    monkeypatch.setattr(store_mod, "_is_interim_task_notification", lambda _payload: False)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert not res.ok
    invariants = {(f.checkpoint, f.invariant) for f in res.failures}
    assert ("cp_01_active_bg_work", "ledger_active_item_ids") in invariants or (
        "cp_01_active_bg_work",
        "ledger_delegation_count",
    ) in invariants


def test_mutation_02_raw_xml_entity_leak_is_caught():
    leaked_workspace = {
        "session": {"provider": "claude", "session_state": {"delegation": {"state": "none", "count": 0, "items": [], "recent_items": []}}},
        "projection": {
            "items": [
                {
                    "event": {
                        "id": "ev-xml-leak",
                        "interaction_kind": "provider_notification",
                        "content_text": 'Background command "[ &quot;$s&quot; = ok ] &amp;&amp; echo" completed',
                        "task_notification": {
                            "summary": 'Background command "[ &quot;$s&quot; = ok ] &amp;&amp; echo" completed',
                            "stream_label": '[ "$s" = ok ] &amp;&amp; echo',
                        },
                    }
                }
            ]
        },
    }
    failures = check_universal_invariants(checkpoint="xml_mutation", workspace=leaked_workspace, subagents=[])
    assert any(f.invariant == "no_raw_xml_entities" and f.layer == "projection" for f in failures)


def test_mutation_03_disabling_subagent_queue_operation_filter_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.storage_v2_workspace as ws_mod

    monkeypatch.setattr(ws_mod, "_filter_subagent_queue_operations", lambda *, items, **_kw: items)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert not res.ok
    assert any(
        f.checkpoint == "cp_01_active_bg_work"
        and f.invariant == "ledger_forbidden_timeline_substring"
        and "subagent-private-poll" in f.detail
        for f in res.failures
    ), res.failures


def test_mutation_04_disabling_subagent_title_fallback_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import tests_lite.fidelity_witness_harness as fw_mod

    monkeypatch.setattr(fw_mod, "_select_provider_title", lambda _facts: None)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "ledger_child_workspace_titles" for f in res.failures), (
        res.failures
    )


def test_mutation_05_mixing_compaction_cap_into_used_percent_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.storage_v2_workspace as ws_mod

    original_hud = ws_mod.project_session_hud

    def _buggy_hud(*args, **kwargs):
        hud = original_hud(*args, **kwargs)
        usage = hud.get("usage_latest")
        if isinstance(usage, dict) and usage.get("compaction_threshold") == 500000:
            usage = {**usage, "used_percent": 76.0}
            hud = {**hud, "usage_latest": usage}
        return hud

    monkeypatch.setattr(ws_mod, "project_session_hud", _buggy_hud)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "claude" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "context_window_denominator_honesty" for f in res.failures), (
        res.failures
    )


def test_mutation_06_disabling_cross_provider_child_projection_is_caught(live_catalog, live_catalog_client, monkeypatch):  # noqa: F811
    import zerg.services.session_state_facts_projector as proj_mod

    monkeypatch.setattr(proj_mod, "_with_active_child_sessions", lambda delegation, **_kw: delegation)
    witness = load_witness(DEFAULT_WITNESS_ROOT / "codex" / "bg_orchestration.witness.json")
    res = replay_witness(witness, live=live_catalog, client=live_catalog_client, check_chunk_splits=False)
    assert not res.ok
    assert any(f.checkpoint == "cp_01_active_bg_work" and f.invariant == "ledger_delegation_state" for f in res.failures), res.failures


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


def test_explicit_missing_engine_bin_raises_instead_of_falling_back(monkeypatch, tmp_path: Path):
    import pytest

    monkeypatch.setenv("LONGHOUSE_ENGINE_BIN", str(tmp_path / "does-not-exist"))
    with pytest.raises(FileNotFoundError):
        resolve_engine_binary()
