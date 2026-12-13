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
from zerg.models.live_store import LiveSession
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


def test_model_capabilities_contract_in_sync_across_python_web_rust():
    """Verify config/model-capabilities.json matches Python, Web TS, Rust catalogd, and Rust engine."""
    import json
    import re

    from zerg.services.model_identity import HARNESS_DEFAULT_EFFORT
    from zerg.services.model_identity import HARNESS_EFFORT_LEVELS
    from zerg.services.model_identity import MULTI_UPSTREAM_HARNESSES
    from zerg.services.model_identity import VARIANT_EFFORT_HARNESSES
    from zerg.services.model_identity import VARIANT_EFFORT_LEVELS_BY_HARNESS

    repo_root = Path(__file__).resolve().parents[2]
    contract = json.loads((repo_root / "config" / "model-capabilities.json").read_text(encoding="utf-8"))
    harnesses = contract["harnesses"]

    # Python matches contract
    assert MULTI_UPSTREAM_HARNESSES == {k for k, v in harnesses.items() if v.get("multi_upstream") is True}
    assert VARIANT_EFFORT_HARNESSES == {k for k, v in harnesses.items() if v.get("effort_mode") == "variant"}
    for name, spec in harnesses.items():
        if spec.get("effort_mode") == "variant":
            assert list(VARIANT_EFFORT_LEVELS_BY_HARNESS[name]) == spec["variant_efforts"]
        elif spec.get("efforts"):
            assert list(HARNESS_EFFORT_LEVELS[name]) == spec["efforts"]
        if spec.get("default_effort") is None:
            assert name not in HARNESS_DEFAULT_EFFORT
        else:
            assert HARNESS_DEFAULT_EFFORT[name] == spec["default_effort"]

    # Web TS matches contract
    ts_src = (repo_root / "web" / "src" / "shared" / "lib" / "consoleEffort.ts").read_text(encoding="utf-8")
    levels_body = re.search(r"CONSOLE_EFFORT_LEVELS[^=]*=\s*\{(?P<body>.*?)\};", ts_src, re.DOTALL)
    assert levels_body is not None
    ts_levels = {prov: json.loads(arr) for prov, arr in re.findall(r"(\w+)\s*:\s*(\[[^\]]+\])", levels_body.group("body"))}
    for prov, levels in ts_levels.items():
        assert levels == harnesses[prov]["efforts"]

    # Rust catalogd validate_console_effort matches contract
    rs_turns = (repo_root / "runtime-host" / "crates" / "longhouse-catalogd" / "src" / "store_console_turns.rs").read_text(encoding="utf-8")
    fn_match = re.search(r"fn validate_console_effort.*?^\}", rs_turns, re.DOTALL | re.MULTILINE)
    assert fn_match is not None
    for prov, raw_arr in re.findall(r'"(\w+)"\s*=>\s*Some\(&(\[[^\]]+\])\)', fn_match.group(0)):
        assert re.findall(r'"([^"]+)"', raw_arr) == harnesses[prov]["efforts"]

    # Rust engine provider_models effort constants match contract
    rs_engine = (repo_root / "engine" / "src" / "provider_models.rs").read_text(encoding="utf-8")
    for const_name, harness_key in (("CLAUDE_EFFORTS", "claude"), ("OMP_EFFORTS", "omp"), ("PI_EFFORTS", "pi")):
        const_match = re.search(rf"const {const_name}:[^=]*=\s*&\[(?P<body>.*?)\];", rs_engine, re.DOTALL)
        assert const_match is not None
        vals = re.findall(r'"([^"]+)"', const_match.group("body"))
        assert vals == harnesses[harness_key]["efforts"]


def test_usage_latest_ignores_subagent_provider_bleed_and_hud_keeps_observed_separate():
    from datetime import timedelta

    from zerg.services.session_provider_facts import project_session_hud

    t0 = datetime(2026, 12, 13, 10, 0, 0, tzinfo=UTC)
    facts = [
        {
            "kind": "step.usage",
            "at": t0,
            "source_position": 1,
            "payload": {
                "provider": "claude",
                "model": "claude-opus-5-5",
                "context_tokens": 25_000,
                "output_tokens": 400,
            },
        },
        {
            "kind": "step.usage",
            "at": t0 + timedelta(seconds=5),
            "source_position": 2,
            "payload": {
                "provider": "codex",
                "model": "gpt-6.2-sol",
                "effort": "xhigh",
                "context_tokens": 9_000,
                "output_tokens": 120,
            },
        },
    ]
    latest = usage_latest(facts, provider="claude")
    assert latest is not None
    assert latest["model"] == "claude-opus-5-5"
    assert latest["effort"] is None

    # project_session_hud keeps usage_latest strictly observed (no effort fabricated).
    hud = project_session_hud(
        facts,
        None,
        base_hud={"provider": "claude"},
    )
    assert hud["usage_latest"]["model"] == "claude-opus-5-5"
    assert hud["usage_latest"]["effort"] is None


def test_machine_model_choices_never_borrows_unavailable_providers(monkeypatch):
    from zerg.services.machine_control_channel import MachineControlConnectionInfo
    from zerg.services.machine_models import machine_model_choices

    now = datetime.now(UTC)
    other = MachineControlConnectionInfo(
        owner_id=1,
        device_id="laptop",
        machine_name="laptop",
        engine_build="test",
        supports=frozenset({"claude.turn_start", "cursor.turn_start", "codex.turn_start"}),
        provider_readiness={"claude": {"state": "ready"}, "cursor": {"state": "ready"}, "codex": {"state": "ready"}},
        connected_at=now,
        last_seen_at=now,
        provider_models={
            "claude": {"default": None, "models": [{"model": "opus", "label": "opus"}]},
            "cursor": {"default": None, "models": [{"model": "gpt-5.3-codex-high", "label": "gpt-5.3-codex-high"}]},
            "codex": {"default": None, "models": [{"model": "gpt-6.2-sol", "label": "GPT-6.2-Sol"}]},
        },
    )
    target = MachineControlConnectionInfo(
        owner_id=1,
        device_id="workbench",
        machine_name="workbench",
        engine_build="test",
        supports=frozenset({"claude.turn_start", "codex.turn_start"}),
        provider_readiness={"claude": {"state": "ready"}, "cursor": {"state": "cli_missing"}},
        connected_at=now,
        last_seen_at=now,
        provider_models={
            "claude": {"default": None, "models": [{"model": "opus", "label": "opus"}]},
        },
    )

    class _Registry:
        def info(self, *, owner_id: int, device_id: str):
            return target if device_id == "workbench" else other

        def list_for_owner(self, *, owner_id: int):
            return [target, other]

        def provider_models(self, *, owner_id: int, device_id: str, provider: str):
            info = self.info(owner_id=owner_id, device_id=device_id)
            return info.provider_models.get(provider)

    monkeypatch.setattr("zerg.services.machine_models.machine_model_history", lambda **_: {"providers": {}})
    resp = machine_model_choices(_Registry(), owner_id=1, device_id="workbench", limit=12)
    providers = {entry.provider for entry in resp.providers}
    assert "claude" in providers
    assert "codex" in providers
    assert "cursor" not in providers


@pytest.mark.asyncio
async def test_catalogd_queued_turn_effort_isolation_and_config_update():
    """Per-turn effort freezes on live_console_turns and PATCH config persists/clears authoritatively."""
    from datetime import timedelta

    from zerg.services.live_catalog_timeline import _selected_effort_from_thread
    from zerg.services.live_catalog_timeline import _selected_model_from_thread

    root = Path("/tmp") / f"lhcd-eff-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    database_path = root / "live.db"
    socket_path = root / "catalogd.sock"
    seed_engine = create_catalog_engine(database_path)
    initialize_catalog_schema(seed_engine)
    now = datetime.now(UTC)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    agy_session_id = str(uuid4())
    agy_thread_id = str(uuid4())
    unmanaged_id = str(uuid4())
    unmanaged_thread_id = str(uuid4())
    try:
        with Session(seed_engine) as db:
            db.add(LiveUser(id=1, email="owner@example.com", role="USER", is_active=True, created_at=now))
            db.add(
                LiveSession(
                    session_id=unmanaged_id,
                    owner_id="1",
                    provider="claude",
                    device_id="workbench",
                    state="idle",
                    started_at=now,
                    last_seen_at=now,
                    updated_at=now,
                )
            )
            db.add(
                LiveSessionCatalog(
                    session_id=unmanaged_id,
                    provider="claude",
                    environment="production",
                    device_id="workbench",
                    cwd="/tmp/repo",
                    started_at=now,
                    last_activity_at=now,
                    primary_thread_id=unmanaged_thread_id,
                    origin_kind="shadow",
                )
            )
            db.add(
                LiveSessionThread(
                    id=unmanaged_thread_id,
                    session_id=unmanaged_id,
                    provider="claude",
                    device_id="workbench",
                    cwd="/tmp/repo",
                    origin_kind="shadow",
                    is_primary=1,
                    created_at=now,
                    updated_at=now,
                )
            )
            db.commit()
    finally:
        seed_engine.dispose()

    daemon = RustCatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    try:
        for sid, tid, prov in ((session_id, thread_id, "claude"), (agy_session_id, agy_thread_id, "antigravity")):
            await client.call(
                "session.console.create.v2",
                {
                    "session": {
                        "session_id": sid,
                        "thread_id": tid,
                        "owner_id": 1,
                        "provider": prov,
                        "device_id": "workbench",
                        "cwd": "/tmp/repo",
                        "started_at": now.isoformat(),
                    }
                },
            )

        # 1. Enqueue turn 1 at high (starting), turn 2 at low (queued), turn 3 at None (queued).
        t1 = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "turn 1",
                    "client_request_id": "req-1",
                    "model": "opus",
                    "effort": "high",
                    "created_at": now.isoformat(),
                }
            },
        )
        assert t1["turn"]["state"] == "starting"
        assert t1["turn"]["provider_config"]["effort"] == "high"

        t2 = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "turn 2",
                    "client_request_id": "req-2",
                    "model": "sonnet",
                    "effort": "low",
                    "created_at": (now + timedelta(seconds=1)).isoformat(),
                }
            },
        )
        assert t2["turn"]["state"] == "queued"
        assert t2["turn"]["provider_config"]["effort"] == "low"

        t3 = await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": "turn 3",
                    "client_request_id": "req-3",
                    "effort": None,
                    "created_at": (now + timedelta(seconds=2)).isoformat(),
                }
            },
        )
        assert t3["turn"]["state"] == "queued"
        assert "effort" not in t3["turn"]["provider_config"]

        # Settle turn 1 -> turn 2 claims its own frozen effort ("low") despite turn 3 clearing thread config!
        s1 = await client.call(
            "session.console.turn.update.v2",
            {
                "turn": {
                    "owner_id": 1,
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "provider": "claude",
                    "run_id": t1["turn"]["run_id"],
                    "device_id": "workbench",
                    "state": "completed",
                    "updated_at": (now + timedelta(seconds=3)).isoformat(),
                }
            },
        )
        assert s1["next_turn"]["turn_id"] == t2["turn"]["turn_id"]
        assert s1["next_turn"]["provider_config"]["model"] == "sonnet"
        assert s1["next_turn"]["provider_config"]["effort"] == "low"

        # Settle turn 2 -> turn 3 claims with NO effort (CLI default)!
        s2 = await client.call(
            "session.console.turn.update.v2",
            {
                "turn": {
                    "owner_id": 1,
                    "session_id": session_id,
                    "thread_id": thread_id,
                    "provider": "claude",
                    "run_id": s1["next_turn"]["run_id"],
                    "device_id": "workbench",
                    "state": "completed",
                    "updated_at": (now + timedelta(seconds=4)).isoformat(),
                }
            },
        )
        assert s2["next_turn"]["turn_id"] == t3["turn"]["turn_id"]
        assert "effort" not in s2["next_turn"]["provider_config"]

        # 2. session.console.config.update.v2 persists model+effort without a send, and can clear to None.
        cfg1 = await client.call(
            "session.console.config.update.v2",
            {
                "config": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "model": "haiku",
                    "effort": "xhigh",
                    "updated_at": (now + timedelta(seconds=5)).isoformat(),
                }
            },
        )
        assert cfg1["found"] is True
        assert cfg1["selected_model"] == "haiku"
        assert cfg1["selected_effort"] == "xhigh"

        snap1 = await client.call("session.read.v2", {"session_id": session_id, "owner_id": 1})
        pt1 = snap1["facts"]["primary_thread"]
        assert _selected_model_from_thread(pt1) == "haiku"
        assert _selected_effort_from_thread(pt1) == "xhigh"

        # Clear model and effort back to Default -> authoritative over older turn rows!
        cfg2 = await client.call(
            "session.console.config.update.v2",
            {
                "config": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "model": None,
                    "effort": None,
                    "updated_at": (now + timedelta(seconds=6)).isoformat(),
                }
            },
        )
        assert cfg2["selected_model"] is None
        assert cfg2["selected_effort"] is None
        snap2 = await client.call("session.read.v2", {"session_id": session_id, "owner_id": 1})
        pt2 = snap2["facts"]["primary_thread"]
        assert _selected_model_from_thread(pt2) is None
        assert _selected_effort_from_thread(pt2) is None

        # 3. Variant harness rejects orthogonal effort via config update.
        bad_agy = await client.call(
            "session.console.config.update.v2",
            {
                "config": {
                    "session_id": agy_session_id,
                    "owner_id": 1,
                    "effort": "high",
                    "updated_at": (now + timedelta(seconds=7)).isoformat(),
                }
            },
        )
        assert bad_agy.get("invalid_effort")

        # 4. Stale earlier-timestamped config update does not overwrite newer state (monotonic config_updated_at).
        stale_cfg = await client.call(
            "session.console.config.update.v2",
            {
                "config": {
                    "session_id": session_id,
                    "owner_id": 1,
                    "model": "stale-model",
                    "effort": "low",
                    "updated_at": (now + timedelta(seconds=5)).isoformat(),
                }
            },
        )
        assert stale_cfg["found"] is True
        assert stale_cfg["selected_model"] is None
        assert stale_cfg["selected_effort"] is None

        # 5. Non-console / unmanaged session rejects config updates with not_console_session.
        unmanaged_cfg = await client.call(
            "session.console.config.update.v2",
            {
                "config": {
                    "session_id": unmanaged_id,
                    "owner_id": 1,
                    "model": "opus",
                    "updated_at": (now + timedelta(seconds=8)).isoformat(),
                }
            },
        )
        assert unmanaged_cfg["found"] is True
        assert unmanaged_cfg.get("unavailable") == "not_console_session"
    finally:
        await client.close()
        await daemon.close()
        for path in root.iterdir():
            path.unlink(missing_ok=True)
        root.rmdir()
