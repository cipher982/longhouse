"""Tests for 4-tier model identity, catalog grouping, history route preservation, and sticky effort."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from pathlib import Path
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session
from tests_lite.live_catalog_harness import RustCatalogDaemon

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveUser
from zerg.services.machine_control_channel import _normalized_provider_models
from zerg.services.model_identity import group_variant_model_rows
from zerg.services.model_identity import parse_model_ref
from zerg.services.model_identity import short_model_name
from zerg.services.session_provider_facts import usage_latest


def test_parse_model_ref_preserves_raw_ids_and_extracts_route():
    sol = parse_model_ref("omp", "global.openai.gpt-6.2-sol", raw_upstream="amazon-bedrock")
    assert sol.display_name == "global.openai.gpt-6.2-sol"
    assert sol.display_route == "bedrock"
    assert sol.wire_model == "amazon-bedrock/global.openai.gpt-6.2-sol"

    # Without an explicit raw_upstream, inferred display alias "bedrock" must NOT be prepended.
    sol_inferred = parse_model_ref("omp", "global.openai.gpt-6.2-sol")
    assert sol_inferred.display_route == "bedrock"
    assert sol_inferred.wire_model == "global.openai.gpt-6.2-sol"

    ergo = parse_model_ref("omp", "global.amazon.ergo-1.0")
    assert ergo.display_name == "global.amazon.ergo-1.0"
    assert ergo.display_route == "bedrock"

    neon = parse_model_ref("omp", "cursor/gemini-4-neon:high")
    assert neon.display_name == "gemini-4-neon"
    assert neon.display_route == "cursor"
    assert neon.effort == "high"
    assert neon.wire_model == "cursor/gemini-4-neon"

    # Non-effort model suffixes like -max or -thinking must NEVER false-split on Cursor.
    codex_max = parse_model_ref("cursor", "gpt-5.1-codex-max")
    assert codex_max.display_name == "gpt-5.1-codex-max"
    assert codex_max.effort is None
    sonnet_thinking = parse_model_ref("cursor", "claude-4.5-sonnet-thinking")
    assert sonnet_thinking.display_name == "claude-4.5-sonnet-thinking"
    assert sonnet_thinking.effort is None


def test_single_upstream_harnesses_hide_redundant_route_except_bedrock_claude():
    codex = parse_model_ref("codex", "gpt-6.2-astra", raw_upstream="openai", raw_effort="xhigh")
    assert codex.display_name == "gpt-6.2-astra"
    assert codex.display_route is None
    assert codex.effort == "xhigh"

    claude_native = parse_model_ref("claude", "claude-opus-5-5", raw_upstream="anthropic", raw_effort="high")
    assert claude_native.display_name == "claude-opus-5-5"
    assert claude_native.display_route is None

    claude_bedrock = parse_model_ref("claude", "us.anthropic.claude-opus-5-5")
    assert claude_bedrock.display_name == "us.anthropic.claude-opus-5-5"
    assert claude_bedrock.display_route == "bedrock"


def test_short_model_name_keeps_raw_ids_and_strips_only_inline_effort():
    assert short_model_name("global.openai.gpt-6.2-sol") == "global.openai.gpt-6.2-sol"
    assert short_model_name("cursor/gemini-4-neon:high") == "cursor/gemini-4-neon"
    assert short_model_name("claude-opus-4-6[1m]") == "claude-opus-4-6[1m]"
    assert short_model_name("Gemini 4 Neon (High)") == "Gemini 4 Neon"


def test_group_variant_model_rows_merges_cursor_and_antigravity_siblings_and_singletons():
    now = datetime.now(UTC)
    rows = [
        {"model": "gemini-4-neon-low", "label": "gemini-4-neon", "source": "machine", "device_id": "workbench", "last_used_at": None},
        {"model": "gemini-4-neon-high", "label": "gemini-4-neon", "source": "machine", "device_id": "workbench", "last_used_at": now},
        {
            "model": "gemini-4-hydrogen-xhigh",
            "label": "gemini-4-hydrogen",
            "source": "history",
            "device_id": "workbench",
            "last_used_at": now,
        },
        {"model": "gemini-4-argon", "label": "gemini-4-argon", "source": "history", "device_id": "workbench", "last_used_at": None},
    ]
    grouped = group_variant_model_rows("antigravity", rows)
    assert len(grouped) == 3
    neon = grouped[0]
    assert neon["label"] == "gemini-4-neon"
    assert neon["efforts"] == ["low", "high"]
    assert neon["default_effort"] == "high"
    assert neon["effort_variants"] == {"low": "gemini-4-neon-low", "high": "gemini-4-neon-high"}
    assert neon["model"] == "gemini-4-neon-high"
    assert neon["last_used_at"] == now

    # Singleton variant row MUST still expose efforts + effort_variants so effort is never hidden.
    hydrogen = grouped[1]
    assert hydrogen["label"] == "gemini-4-hydrogen"
    assert hydrogen["model"] == "gemini-4-hydrogen-xhigh"
    assert hydrogen["efforts"] == ["xhigh"]
    assert hydrogen["default_effort"] == "xhigh"
    assert hydrogen["effort_variants"] == {"xhigh": "gemini-4-hydrogen-xhigh"}

    # Suffix-less singleton stays untouched.
    assert grouped[2]["model"] == "gemini-4-argon"
    assert grouped[2].get("effort_variants") is None


def test_provider_models_dedupes_omp_prefixed_unprefixed_and_skips_disabled_pi_rows():
    from zerg.services.machine_control_channel import MachineControlChannelRegistry
    from zerg.services.machine_models import _provider_models

    registry = MachineControlChannelRegistry()
    older = datetime(2026, 12, 12, 10, 0, tzinfo=UTC)
    newer = datetime(2026, 12, 12, 14, 0, tzinfo=UTC)

    omp = _provider_models(
        registry,
        owner_id=1,
        device_id="workbench",
        provider="omp",
        history=[
            {"model": "global.openai.gpt-6.2-sol", "device_id": "workbench", "last_used_at": newer},
            {"model": "amazon-bedrock/global.openai.gpt-6.2-sol", "device_id": "workbench", "last_used_at": older},
            {"model": "cursor/gemini-4-neon", "device_id": "workbench", "last_used_at": newer},
        ],
    )
    bedrock_rows = [m for m in omp.models if m.label == "global.openai.gpt-6.2-sol"]
    assert len(bedrock_rows) == 1
    assert bedrock_rows[0].model == "amazon-bedrock/global.openai.gpt-6.2-sol"
    assert bedrock_rows[0].upstream_provider == "bedrock"
    assert bedrock_rows[0].last_used_at == newer

    pi = _provider_models(
        registry,
        owner_id=1,
        device_id="workbench",
        provider="pi",
        history=[
            {"model": "~deepseek/deepseek-v4-flash-latest", "device_id": "workbench", "last_used_at": newer},
            {"model": "deepseek/deepseek-v4-flash-0731", "device_id": "workbench", "last_used_at": older},
        ],
    )
    assert [m.model for m in pi.models] == ["deepseek/deepseek-v4-flash-0731"]
    assert all(not (m.upstream_provider or "").startswith("~") for m in pi.models)


def test_antigravity_real_history_never_hides_effort_on_singleton_rows():
    from zerg.services.machine_control_channel import MachineControlChannelRegistry
    from zerg.services.machine_models import _provider_models

    registry = MachineControlChannelRegistry()
    now = datetime(2026, 12, 12, 19, 0, tzinfo=UTC)
    agy = _provider_models(
        registry,
        owner_id=1,
        device_id="workbench",
        provider="antigravity",
        history=[
            {"model": "gemini-4-neon-high", "device_id": "workbench", "last_used_at": now},
            {"model": "gemini-4-neon-xhigh", "device_id": "workbench", "last_used_at": now},
            {"model": "gemini-4-neon-medium", "device_id": "workbench", "last_used_at": now},
            {"model": "gemini-4-hydrogen-xhigh", "device_id": "workbench", "last_used_at": now},
            {"model": "gemini-4-carbon-medium", "device_id": "workbench", "last_used_at": now},
            {"model": "gemini-4-argon", "device_id": "workbench", "last_used_at": now},
        ],
    )
    by_label = {m.label: m for m in agy.models}
    assert by_label["gemini-4-neon"].efforts == ["medium", "high", "xhigh"]
    assert by_label["gemini-4-hydrogen"].efforts == ["xhigh"]
    assert by_label["gemini-4-hydrogen"].effort_variants == {"xhigh": "gemini-4-hydrogen-xhigh"}
    assert by_label["gemini-4-carbon"].efforts == ["medium"]
    assert by_label["gemini-4-carbon"].effort_variants == {"medium": "gemini-4-carbon-medium"}
    assert by_label["gemini-4-argon"].efforts == []


def test_selected_model_from_thread_prefers_latest_turn_model_when_thread_config_is_stale():
    from zerg.services.live_catalog_timeline import _selected_model_from_thread

    # Reproduces historical pre-sticky-config divergence where turn 3 ran neon while thread config stayed hydrogen.
    thread = {
        "provider_config_json": '{"model": "gemini-4-hydrogen-xhigh"}',
        "latest_turn_model": "gemini-4-neon-xhigh",
    }
    assert _selected_model_from_thread(thread) == "gemini-4-neon-xhigh"

    # When latest_turn_model is None (legacy turn or cleared to Default), thread config applies.
    assert _selected_model_from_thread({"provider_config_json": '{"model": "gpt-6.2-sol"}', "latest_turn_model": None}) == "gpt-6.2-sol"
    assert _selected_model_from_thread({"provider_config_json": None, "latest_turn_model": None}) is None


def test_usage_latest_projects_structured_model_label_and_route_for_omp():
    t0 = datetime(2026, 12, 12, 15, 0, tzinfo=UTC)
    facts = [
        {
            "kind": "step.usage",
            "at": t0,
            "payload": {
                "provider": "omp",
                "native_provider": "amazon-bedrock",
                "model": "global.openai.gpt-6.2-sol",
                "effort": "high",
                "context_tokens": 248_000,
                "output_tokens": 500,
            },
        }
    ]
    latest = usage_latest(facts, provider="omp")
    assert latest is not None
    assert latest["model_label"] == "global.openai.gpt-6.2-sol"
    assert latest["upstream_provider"] == "bedrock"
    assert latest["effort"] == "high"
    assert latest["label"] == "global.openai.gpt-6.2-sol · bedrock · high · 248k ctx"


def test_normalized_provider_models_preserves_efforts_and_upstream():
    normalized = _normalized_provider_models(
        {
            "OMP": {
                "default": {
                    "model": "cursor/gemini-4-neon",
                    "upstream_provider": "cursor",
                    "effort": "HIGH",
                },
                "models": [
                    {
                        "model": "cursor/gemini-4-neon",
                        "upstream_provider": "cursor",
                        "efforts": ["low", "medium", "high", "low"],
                        "default_effort": "HIGH",
                    }
                ],
            }
        }
    )
    assert "omp" in normalized
    entry = normalized["omp"]
    assert entry["default"]["upstream_provider"] == "cursor"
    assert entry["default"]["effort"] == "high"
    assert entry["models"][0]["efforts"] == ["low", "medium", "high"]
    assert entry["models"][0]["default_effort"] == "high"


@pytest.mark.asyncio
async def test_sticky_mid_session_model_and_effort_updates_thread_provider_config():
    root = Path("/tmp") / f"lhcd-sticky-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    database_path = root / "sticky.db"
    socket_path = root / "catalogd.sock"
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        session_id = str(uuid4())
        thread_id = str(uuid4())
        await client.call(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "owner_id": 1,
                    "provider": "omp",
                    "device_id": "cinder",
                    "cwd": "/tmp/zeta",
                    "provider_config": {"model": "cursor/gemini-4-neon", "effort": "medium"},
                    "started_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        # Turn 1 overrides both model and effort -> sticky on thread.
        first = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "switch model",
                    "client_request_id": "sticky-1",
                    "model": "amazon-bedrock/global.openai.gpt-6.2-sol",
                    "effort": "xhigh",
                    "created_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        assert first["turn"]["provider_config"]["model"] == "amazon-bedrock/global.openai.gpt-6.2-sol"
        assert first["turn"]["provider_config"]["effort"] == "xhigh"

        # Turn 2 omits model and effort -> inherits the sticky values.
        second = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "follow up",
                    "client_request_id": "sticky-2",
                    "created_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        assert second["turn"]["provider_config"]["model"] == "amazon-bedrock/global.openai.gpt-6.2-sol"
        assert second["turn"]["provider_config"]["effort"] == "xhigh"

        # Turn 3 explicitly clears model back to Default (None) -> clears sticky model.
        third = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "back to default",
                    "client_request_id": "sticky-3",
                    "model": None,
                    "created_at": datetime.now(UTC).isoformat(),
                }
            },
        )
        assert "model" not in third["turn"]["provider_config"]
        assert third["turn"]["provider_config"]["effort"] == "xhigh"
    finally:
        await client.close()
        await daemon.close()
        check_engine = create_catalog_engine(database_path)
        try:
            with Session(check_engine) as db:
                thread = db.get(LiveSessionThread, thread_id)
                assert thread is not None
                assert "model" not in (thread.provider_config_json or "")
                assert '"effort":"xhigh"' in (thread.provider_config_json or "").replace(" ", "")
        finally:
            check_engine.dispose()
            for path in root.iterdir():
                path.unlink(missing_ok=True)
            root.rmdir()


def test_effort_contract_matches_web_and_accepts_codex_ultra_and_opencode():
    import json
    import re
    from pathlib import Path

    from zerg.services.model_identity import HARNESS_DEFAULT_EFFORT
    from zerg.services.model_identity import filter_efforts_for_harness
    from zerg.services.model_identity import resolve_console_effort

    ts_path = Path(__file__).resolve().parents[2] / "web" / "src" / "shared" / "lib" / "consoleEffort.ts"
    source = ts_path.read_text(encoding="utf-8")
    levels_match = re.search(r"CONSOLE_EFFORT_LEVELS[^=]*=\s*\{(?P<body>.*?)\};", source, re.DOTALL)
    assert levels_match is not None
    for provider, raw_list in re.findall(r"(\w+)\s*:\s*(\[[^\]]+\])", levels_match.group("body")):
        for level in json.loads(raw_list):
            assert resolve_console_effort(provider, level, allow_clear=True) == level

    defaults_match = re.search(r"CONSOLE_EFFORT_DEFAULT[^=]*=\s*\{(?P<body>.*?)\};", source, re.DOTALL)
    assert defaults_match is not None
    web_defaults = dict(re.findall(r'(\w+)\s*:\s*"([^"]+)"', defaults_match.group("body")))
    assert web_defaults == HARNESS_DEFAULT_EFFORT

    # Codex models_cache levels (including none, minimal, ultra) and OpenCode variants pass validation.
    for level in ("none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"):
        assert resolve_console_effort("codex", level, allow_clear=True) == level
    assert resolve_console_effort("opencode", "high", allow_clear=True) == "high"
    assert resolve_console_effort("opencode", None) is None
    assert filter_efforts_for_harness("codex", ["ultra", "bogus", "none", "high"]) == ["none", "high", "ultra"]


def test_openrouter_nested_model_and_claude_bedrock_vertex_routes():
    # OpenRouter model with vendor slash keeps explicit openrouter route (M1) and full vendor/model id.
    or_ref = parse_model_ref("pi", "deepseek/deepseek-v4", raw_upstream="openrouter")
    assert or_ref.display_route == "openrouter"
    assert or_ref.wire_model == "openrouter/deepseek/deepseek-v4"
    assert or_ref.display_name == "deepseek/deepseek-v4"

    # Claude on Bedrock (unprefixed) and Vertex (@YYYYMMDD) surface route (M4) with full raw id.
    bedrock_claude = parse_model_ref("claude", "anthropic.claude-opus-5-5")
    assert bedrock_claude.display_route == "bedrock"
    assert bedrock_claude.display_name == "anthropic.claude-opus-5-5"

    vertex_claude = parse_model_ref("claude", "claude-sonnet-4@20250514")
    assert vertex_claude.display_route == "vertex"
    assert vertex_claude.display_name == "claude-sonnet-4@20250514"


def test_machine_models_preserves_effort_only_default_and_clamps_efforts():
    from types import SimpleNamespace

    from zerg.services.machine_models import _provider_models

    class _FakeRegistry:
        def provider_models(self, *, owner_id: int, device_id: str, provider: str):
            assert provider == "codex"
            return {
                "default": {"model": None, "label": None, "effort": "high"},
                "models": [
                    {
                        "model": "gpt-6.2-sol",
                        "efforts": ["medium", "ultra", "bogus-level"],
                        "default_effort": "high",
                    }
                ],
            }

        def list_for_owner(self, *, owner_id: int):
            return []

    result = _provider_models(_FakeRegistry(), owner_id=1, device_id="cinder", provider="codex", history=[])
    assert result.default is not None
    assert result.default.effort == "high"
    assert result.default_effort == "high"
    assert result.models[0].efforts == ["medium", "ultra"]


@pytest.mark.asyncio
async def test_helm_origin_console_turn_does_not_mutate_thread_provider_config_and_rejects_bad_effort():
    root = Path("/tmp") / f"lhcd-helm-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    database_path = root / "helm-origin.db"
    socket_path = root / "catalogd.sock"
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    now = datetime.now(UTC)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    engine.dispose()

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        await client.call(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "owner_id": 1,
                    "provider": "codex",
                    "device_id": "cinder",
                    "cwd": "/tmp/repo",
                    "project": "repo",
                    "provider_config": {},
                    "started_at": now.isoformat(),
                }
            },
        )
    finally:
        await client.close()
        await daemon.close()

    # Flip the session into a Helm-origin ended session before restarting catalogd.
    seed_engine = create_catalog_engine(database_path)
    try:
        with Session(seed_engine) as db:
            cat = db.get(LiveSessionCatalog, session_id)
            assert cat is not None
            cat.origin_kind = "terminal"
            thread = db.get(LiveSessionThread, thread_id)
            assert thread is not None
            thread.provider_config_json = '{"permission_mode": "default"}'
            db.add(
                LiveSessionThreadAlias(
                    thread_id=thread_id,
                    provider="codex",
                    alias_kind="provider_session_id",
                    alias_value="thr_helm_1",
                    first_seen_at=now,
                    last_seen_at=now,
                )
            )
            db.add(
                LiveSessionRun(
                    id=str(uuid4()),
                    thread_id=thread_id,
                    provider="codex",
                    host_id="cinder",
                    cwd="/tmp/repo",
                    launch_origin="longhouse_spawned",
                    started_at=now,
                    ended_at=now,
                )
            )
            db.commit()
    finally:
        seed_engine.dispose()

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        bad = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "bad effort",
                    "client_request_id": "helm-bad-effort",
                    "effort": "totally-bogus",
                    "created_at": now.isoformat(),
                }
            },
        )
        assert bad.get("invalid_effort")

        good = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "continue in console",
                    "client_request_id": "helm-good-1",
                    "model": "gpt-6.2-sol",
                    "effort": "ultra",
                    "created_at": now.isoformat(),
                }
            },
        )
        assert good["created"] is True
        assert good["turn"]["provider_config"]["model"] == "gpt-6.2-sol"
        assert good["turn"]["provider_config"]["effort"] == "ultra"
        assert "permission_mode" not in good["turn"]["provider_config"]
    finally:
        await client.close()
        await daemon.close()
        check_engine = create_catalog_engine(database_path)
        try:
            with Session(check_engine) as db:
                thread = db.get(LiveSessionThread, thread_id)
                assert thread is not None
                import json as _json

                persisted = _json.loads(thread.provider_config_json or "{}")
                assert persisted["permission_mode"] == "default"
                assert persisted["model"] == "gpt-6.2-sol"
                assert persisted["effort"] == "ultra"
        finally:
            check_engine.dispose()
            for path in root.iterdir():
                path.unlink(missing_ok=True)
            root.rmdir()
