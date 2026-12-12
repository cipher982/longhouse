"""Tests for 4-tier model identity, catalog grouping, history route preservation, and sticky effort."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from uuid import uuid4

from sqlalchemy.orm import Session

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveUser
from zerg.services.machine_control_channel import _normalized_provider_models
from zerg.services.model_identity import group_variant_model_rows
from zerg.services.model_identity import parse_model_ref
from zerg.services.model_identity import short_model_name
from zerg.services.session_provider_facts import usage_latest


def test_parse_model_ref_strips_bedrock_prefixes_and_preserves_route():
    sol = parse_model_ref("omp", "global.openai.gpt-6.2-sol", raw_upstream="amazon-bedrock")
    assert sol.display_name == "gpt 6.2 sol"
    assert sol.display_route == "bedrock"
    assert sol.wire_model == "amazon-bedrock/global.openai.gpt-6.2-sol"

    ergo = parse_model_ref("omp", "global.amazon.ergo-1.0")
    assert ergo.display_name == "ergo 1.0"
    assert ergo.display_route == "bedrock"

    neon = parse_model_ref("omp", "cursor/gemini-4-neon:high")
    assert neon.display_name == "gemini 4 neon"
    assert neon.display_route == "cursor"
    assert neon.effort == "high"
    assert neon.wire_model == "cursor/gemini-4-neon"


def test_single_upstream_harnesses_hide_redundant_route_except_bedrock_claude():
    codex = parse_model_ref("codex", "gpt-6.2-astra", raw_upstream="openai", raw_effort="xhigh")
    assert codex.display_name == "gpt 6.2 astra"
    assert codex.display_route is None
    assert codex.effort == "xhigh"

    claude_native = parse_model_ref("claude", "claude-opus-5-5", raw_upstream="anthropic", raw_effort="high")
    assert claude_native.display_name == "opus 5.5"
    assert claude_native.display_route is None

    claude_bedrock = parse_model_ref("claude", "us.anthropic.claude-opus-5-5")
    assert claude_bedrock.display_name == "opus 5.5"
    assert claude_bedrock.display_route == "bedrock"


def test_short_model_name_handles_bedrock_colon_effort_and_1m():
    assert short_model_name("global.openai.gpt-6.2-sol") == "gpt 6.2 sol"
    assert short_model_name("cursor/gemini-4-neon:high") == "gemini 4 neon"
    assert short_model_name("claude-opus-4-6[1m]") == "opus 4.6 (1m)"
    assert short_model_name("Gemini 4 Neon (High)") == "gemini 4 neon"


def test_group_variant_model_rows_merges_cursor_and_antigravity_siblings():
    now = datetime.now(UTC)
    rows = [
        {"model": "gemini-4-neon-low", "label": "gemini 4 neon low", "source": "machine", "device_id": "cinder", "last_used_at": None},
        {"model": "gemini-4-neon-high", "label": "gemini 4 neon high", "source": "machine", "device_id": "cinder", "last_used_at": now},
        {"model": "gemini-4-hydrogen", "label": "gemini 4 hydrogen", "source": "machine", "device_id": "cinder", "last_used_at": None},
    ]
    grouped = group_variant_model_rows("antigravity", rows)
    assert len(grouped) == 2
    neon = grouped[0]
    assert neon["label"] == "gemini 4 neon"
    assert neon["efforts"] == ["low", "high"]
    assert neon["default_effort"] == "high"
    assert neon["effort_variants"] == {"low": "gemini-4-neon-low", "high": "gemini-4-neon-high"}
    assert neon["model"] == "gemini-4-neon-high"
    assert neon["last_used_at"] == now
    # Singleton without siblings stays untouched.
    assert grouped[1]["model"] == "gemini-4-hydrogen"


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
    assert latest["model_label"] == "gpt 6.2 sol"
    assert latest["upstream_provider"] == "bedrock"
    assert latest["effort"] == "high"
    assert latest["label"] == "gpt 6.2 sol · bedrock · high · 248k ctx"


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


def test_sticky_mid_session_model_and_effort_updates_thread_provider_config(tmp_path):
    engine = create_catalog_engine(tmp_path / "sticky.db")
    initialize_catalog_schema(engine)
    try:
        with Session(engine) as db:
            db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
            db.commit()
        store = CatalogStore(engine)
        session_id = str(uuid4())
        thread_id = str(uuid4())
        store.create_console_session(
            data={
                "session_id": session_id,
                "thread_id": thread_id,
                "owner_id": 1,
                "provider": "omp",
                "device_id": "cinder",
                "cwd": "/tmp/zeta",
                "provider_config": {"model": "cursor/gemini-4-neon", "effort": "medium"},
                "started_at": datetime.now(UTC),
            }
        )
        # Turn 1 overrides both model and effort -> sticky on thread.
        first = store.enqueue_console_turn(
            data={
                "session_id": session_id,
                "owner_id": 1,
                "message": "switch model",
                "client_request_id": "sticky-1",
                "model": "amazon-bedrock/global.openai.gpt-6.2-sol",
                "effort": "xhigh",
                "created_at": datetime.now(UTC),
            }
        )
        assert first["turn"]["provider_config"]["model"] == "amazon-bedrock/global.openai.gpt-6.2-sol"
        assert first["turn"]["provider_config"]["effort"] == "xhigh"

        # Turn 2 omits model and effort -> inherits the sticky values.
        second = store.enqueue_console_turn(
            data={
                "session_id": session_id,
                "owner_id": 1,
                "message": "follow up",
                "client_request_id": "sticky-2",
                "created_at": datetime.now(UTC),
            }
        )
        assert second["turn"]["provider_config"]["model"] == "amazon-bedrock/global.openai.gpt-6.2-sol"
        assert second["turn"]["provider_config"]["effort"] == "xhigh"

        # Turn 3 explicitly clears model back to Default (None) -> clears sticky model.
        third = store.enqueue_console_turn(
            data={
                "session_id": session_id,
                "owner_id": 1,
                "message": "back to default",
                "client_request_id": "sticky-3",
                "model": None,
                "created_at": datetime.now(UTC),
            }
        )
        assert "model" not in third["turn"]["provider_config"]
        assert third["turn"]["provider_config"]["effort"] == "xhigh"
        with Session(engine) as db:
            thread = db.get(LiveSessionThread, thread_id)
            assert thread is not None
            assert "model" not in (thread.provider_config_json or "")
            assert '"effort": "xhigh"' in (thread.provider_config_json or "")
    finally:
        engine.dispose()
