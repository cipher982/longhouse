from __future__ import annotations

import json
import os
from dataclasses import replace
from pathlib import Path

import pytest
import yaml

from zerg.provider_contract.managed_provider_contract_manifest import _adapter_digest
from zerg.provider_contract.managed_provider_contract_manifest import _validate_auth_probe
from zerg.provider_contract.managed_provider_contract_manifest import _validate_machine_control_supports
from zerg.provider_contract.managed_provider_contract_manifest import _validate_operation_evidence
from zerg.provider_contract.managed_provider_contract_manifest import _validate_required_assertions
from zerg.provider_contract.managed_provider_contract_manifest import managed_provider_contract_items
from zerg.provider_contract.managed_provider_contract_manifest import normalize_contract_manifest
from zerg.provider_contract.managed_provider_contract_manifest import proof_backed_operation_evidence
from zerg.provider_contract.managed_provider_contract_manifest import render_contract_manifest_json
from zerg.provider_contract.managed_provider_contract_manifest import validate_generated_contract_manifest
from zerg.provider_contract.provider_cli_contract import PROVIDER_CLI_BINARY_BY_PROVIDER
from zerg.provider_contract.provider_cli_contract import PROVIDER_CLI_ENV_BY_PROVIDER
from zerg.provider_contract.managed_provider_contracts import _contracts_by_control_plane
from zerg.provider_contract.managed_provider_contracts import all_managed_provider_contracts
from zerg.provider_contract.managed_provider_contracts import contract_for_control_plane
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.provider_contract.managed_provider_contracts import control_plane_for_provider
from zerg.provider_contract.managed_provider_contracts import factory_provider_names
from zerg.provider_contract.managed_provider_contracts import machine_control_capability_for_command
from zerg.provider_contract.managed_provider_contracts import machine_control_operations_by_provider
from zerg.provider_contract.managed_provider_contracts import managed_provider_names
from zerg.provider_contract.managed_provider_contracts import managed_transport_for_control_plane
from zerg.provider_contract.managed_provider_contracts import provider_for_control_plane
from zerg.provider_contract.managed_provider_contracts import run_once_supported_providers
from zerg.provider_contract.managed_provider_contracts import steer_control_planes
from zerg.provider_contract.managed_provider_contracts import managed_launch_control_planes
from zerg.services.session_kernel_projection import direct_machine_control_planes
from zerg.provider_contract.session_execution_home import ManagedSessionTransport


def _manifest_item(provider: str = "test") -> dict:
    return {
        "provider": provider,
        "adapter_sources": ["server/zerg/provider_contract/managed_provider_contract_manifest.py"],
        "launch_local": True,
        "reattach": True,
        "send_input": True,
        "interrupt": True,
        "steer_active_turn": True,
        "answer_pause": True,
        "terminate": True,
        "tail_output": True,
        "runtime_phase": True,
        "transcript_binding": True,
        "startup_coordination_context": True,
        "run_once": False,
        "turn_start": True,
        "fork_thread": False,
        "operation_evidence": {
            "launch_local": {"level": "hermetic", "source": "test"},
            "reattach": {"level": "hermetic", "source": "test"},
            "send_input": {"level": "hermetic", "source": "test"},
            "interrupt": {"level": "hermetic", "source": "test"},
            "steer_active_turn": {"level": "hermetic", "source": "test"},
            "answer_pause": {"level": "hermetic", "source": "test"},
            "terminate": {"level": "hermetic", "source": "test"},
            "tail_output": {"level": "hermetic", "source": "test"},
            "runtime_phase": {"level": "hermetic", "source": "test"},
            "transcript_binding": {"level": "hermetic", "source": "test"},
            "run_once": {"level": "none", "source": "test"},
            "turn_start": {"level": "hermetic", "source": "test"},
            "fork_thread": {"level": "none", "source": "test"},
        },
    }


def test_managed_provider_contract_matrix_covers_launch_scope_providers():
    assert managed_provider_names() == frozenset({"codex", "claude", "opencode", "antigravity", "cursor", "pi", "omp"})
    assert {contract.provider for contract in all_managed_provider_contracts()} == managed_provider_names()


def test_omp_helm_contract_declares_the_native_managed_transport():
    omp = contract_for_provider("omp")

    assert omp is not None
    assert omp.support_tier == "launch"
    assert omp.requires_longhouse_cli is False
    assert omp.release_channel.coordinate.endswith("00085d4e7dfdcfbf302c122fa2682b410a0f43d1")
    assert omp.release_channel.platform_artifacts["darwin-aarch64"] == "omp-darwin-arm64"
    assert omp.operation_evidence_for("answer_pause")["disposition"] == "not_implemented"
    assert omp.managed_transport == ManagedSessionTransport.OMP_HELM_CHANNEL
    assert omp.control_plane == "omp_helm_channel"
    assert omp.external_event_channel == "omp_helm_channel"
    assert omp.control_planes == ("omp_helm_channel",)
    assert ManagedSessionTransport.for_provider("omp") == ManagedSessionTransport.OMP_HELM_CHANNEL


def test_managed_provider_contract_manifest_is_generated_from_schema():
    repo_root = Path(__file__).resolve().parents[2]
    schema_path = repo_root / "schemas" / "managed_providers.yml"
    manifest_path = repo_root / "server" / "zerg" / "config" / "managed_provider_contracts.json"

    schema_payload = yaml.safe_load(schema_path.read_text(encoding="utf-8"))
    manifest_payload = json.loads(manifest_path.read_text(encoding="utf-8"))

    assert normalize_contract_manifest(schema_payload) == normalize_contract_manifest(manifest_payload)
    assert render_contract_manifest_json(schema_payload) == manifest_path.read_text(encoding="utf-8")


def test_managed_provider_contract_rejects_unknown_safe_managed_session_scenario():
    repo_root = Path(__file__).resolve().parents[2]
    schema_payload = yaml.safe_load((repo_root / "schemas" / "managed_providers.yml").read_text(encoding="utf-8"))
    schema_payload["providers"][0]["harness_safe_managed_session_scenarios"] = ["unknown_scenario"]

    with pytest.raises(ValueError, match="harness_safe_managed_session_scenarios"):
        normalize_contract_manifest(schema_payload)


def test_release_channels_are_typed_and_cover_every_provider() -> None:
    channels = {contract.provider: contract.release_channel for contract in all_managed_provider_contracts()}

    assert channels["claude"].channel == "npm_registry"
    assert channels["claude"].coordinate == "@anthropic-ai/claude-code"
    assert channels["codex"].platform_artifacts["darwin-aarch64"] == "codex-aarch64-apple-darwin.tar.gz"
    assert channels["codex"].platform_artifacts["linux-x86_64"] == (
        "codex-x86_64-unknown-linux-musl.tar.gz",
        "codex-package-x86_64-unknown-linux-musl.tar.gz",
    )
    assert channels["opencode"].version_discovery == "stable_github_releases"
    assert channels["cursor"].channel == "observed_only"
    assert channels["cursor"].platform_artifacts == {}


def test_release_channel_rejects_an_inconsistent_discovery_policy() -> None:
    repo_root = Path(__file__).resolve().parents[2]
    schema_payload = yaml.safe_load((repo_root / "schemas/managed_providers.yml").read_text(encoding="utf-8"))
    schema_payload["providers"][0]["release_channel"]["version_discovery"] = "npm_latest_dist_tag"

    with pytest.raises(ValueError, match="internally inconsistent"):
        normalize_contract_manifest(schema_payload)


def test_generated_runtime_manifest_does_not_require_repository_sources(monkeypatch):
    manifest_path = Path(__file__).resolve().parents[1] / "zerg" / "config" / "managed_provider_contracts.json"
    payload = json.loads(manifest_path.read_text())
    monkeypatch.setattr(
        "zerg.provider_contract.managed_provider_contract_manifest._adapter_digest",
        lambda _item: (_ for _ in ()).throw(AssertionError("runtime must not read adapter sources")),
    )
    monkeypatch.setattr(
        "zerg.provider_contract.managed_provider_contract_manifest._source_digest",
        lambda **_kwargs: (_ for _ in ()).throw(AssertionError("runtime must not read oracle sources")),
    )

    validated = validate_generated_contract_manifest(payload)

    assert len(validated["providers"]) == 7


def test_generated_runtime_manifest_refuses_a_stored_adapter_digest():
    manifest_path = Path(__file__).resolve().parents[1] / "zerg" / "config" / "managed_provider_contracts.json"
    payload = json.loads(manifest_path.read_text())
    payload["providers"][0]["adapter_digest"] = "a" * 64

    with pytest.raises(ValueError, match="adapter_digest is computed from adapter_sources"):
        validate_generated_contract_manifest(payload)


def test_normalizing_drops_a_stored_adapter_digest():
    schema = yaml.safe_load((Path(__file__).resolve().parents[2] / "schemas" / "managed_providers.yml").read_text())
    schema["providers"][0]["adapter_digest"] = "a" * 64

    normalized = normalize_contract_manifest(schema)

    assert "adapter_digest" not in normalized["providers"][0]
    validate_generated_contract_manifest(normalized)


def test_contract_adapter_digest_is_computed_from_the_sources_on_disk():
    repo = Path(__file__).resolve().parents[2]
    manifest_path = repo / "server" / "zerg" / "config" / "managed_provider_contracts.json"
    items = {item["provider"]: item for item in json.loads(manifest_path.read_text())["providers"]}
    for contract in all_managed_provider_contracts():
        expected = _adapter_digest(items[contract.provider], source_root=repo)
        assert contract.adapter_digest == expected
        assert len(contract.adapter_digest) == 64


def test_contract_adapter_digest_reads_longhouse_source_root(monkeypatch, tmp_path):
    repo = Path(__file__).resolve().parents[2]
    contract = contract_for_provider("codex")
    for relative in contract.adapter_sources:
        target = tmp_path / relative
        target.parent.mkdir(parents=True, exist_ok=True)
        target.write_bytes((repo / relative).read_bytes())
    monkeypatch.setenv("LONGHOUSE_SOURCE_ROOT", str(tmp_path))
    assert contract.adapter_digest == _adapter_digest(
        {"provider": "codex", "adapter_sources": list(contract.adapter_sources)}, source_root=repo
    )

    first = tmp_path / contract.adapter_sources[0]
    first.write_bytes(first.read_bytes() + b"\n// edited")
    assert contract.adapter_digest != _adapter_digest(
        {"provider": "codex", "adapter_sources": list(contract.adapter_sources)}, source_root=repo
    )

    first.unlink()
    with pytest.raises(ValueError, match="adapter source not found"):
        contract.adapter_digest


def test_provider_cli_catalog_matches_managed_provider_contracts():
    assert set(PROVIDER_CLI_BINARY_BY_PROVIDER) == managed_provider_names()
    assert set(PROVIDER_CLI_ENV_BY_PROVIDER) == managed_provider_names()


def test_startup_coordination_context_support_is_explicit():
    assert {contract.provider: contract.startup_coordination_context for contract in all_managed_provider_contracts()} == {
        "codex": False,
        "claude": True,
        "opencode": False,
        "antigravity": False,
        "cursor": False,
        "pi": False,
        "omp": False,
    }


def test_control_plane_index_rejects_contract_collisions():
    codex = contract_for_provider("codex")
    claude = contract_for_provider("claude")

    assert codex is not None and claude is not None
    duplicate_claude = replace(claude, control_plane=codex.control_plane, control_plane_aliases=())

    with pytest.raises(ValueError, match="claimed by both codex and claude"):
        _contracts_by_control_plane((codex, duplicate_claude))


@pytest.mark.parametrize(
    ("mutator", "message"),
    [
        (lambda item: item.pop("operation_evidence"), "operation_evidence must be an object"),
        (lambda item: item["operation_evidence"].pop("send_input"), "operation_evidence missing send_input"),
        (
            lambda item: item["operation_evidence"].__setitem__("made_up", {"level": "none", "source": "x"}),
            "unknown keys made_up",
        ),
        (
            lambda item: item["operation_evidence"]["send_input"].__setitem__("level", "bogus"),
            "level must be one of",
        ),
        (
            lambda item: item["operation_evidence"]["send_input"].__setitem__("source", ""),
            "source must be a non-empty string",
        ),
        (
            lambda item: item["operation_evidence"]["send_input"].__setitem__("level", "none"),
            "supported operation send_input",
        ),
        (
            lambda item: (
                item.__setitem__("steer_active_turn", False),
                item["operation_evidence"]["steer_active_turn"].__setitem__("level", "hermetic"),
            ),
            "unsupported operation steer_active_turn",
        ),
        (
            lambda item: item["operation_evidence"]["send_input"].__setitem__("next", ""),
            "next must be a non-empty string",
        ),
    ],
)
def test_operation_evidence_validation_rejects_drift(mutator, message):
    item = _manifest_item()
    mutator(item)

    with pytest.raises(ValueError, match=message):
        _validate_operation_evidence(item)


_LIVE_PROOF = {
    "id": "send_idle",
    "scenario_id": "helm_lifecycle",
    "oracle_source": "server/zerg/qa/pi_helm_lifecycle.py",
    "minimum_scenario_revision": 1,
    "acceptable_evidence": ["live_token"],
    "max_age_seconds": 604800,
}


def _proof_backed(item: dict, operation: str = "send_input") -> dict:
    entry = item["operation_evidence"][operation]
    entry.pop("level", None)
    entry.pop("source", None)
    entry["disposition"] = "implemented"
    entry["required_assertions"] = [dict(_LIVE_PROOF)]
    return entry


def test_operation_evidence_derives_level_and_source_from_required_assertions():
    assert proof_backed_operation_evidence([_LIVE_PROOF]) == {
        "level": "live_token",
        "source": "factory assertions: send_idle",
    }
    scripted = {**_LIVE_PROOF, "acceptable_evidence": ["scripted_model"]}
    assert proof_backed_operation_evidence([scripted]) == {
        "level": "scripted_model",
        "source": "factory assertions: send_idle",
    }
    pi = contract_for_provider("pi")
    assert pi is not None
    steer = pi.operation_evidence_for("steer_active_turn")
    assert steer["level"] == "live_token"
    assert steer["source"] == "factory assertions: pi_helm_steer_active"
    assert len(steer["required_assertions"][0]["oracle_digest"]) == 64


def test_operation_evidence_accepts_scripted_model_assertions():
    item = _manifest_item()
    entry = _proof_backed(item)
    entry["required_assertions"][0]["acceptable_evidence"] = ["scripted_model"]
    entry.update(proof_backed_operation_evidence(entry["required_assertions"]))

    _validate_required_assertions("test", entry["required_assertions"])


def test_required_evidence_classes_bind_independent_freshness() -> None:
    assertion = {
        **_LIVE_PROOF,
        "acceptable_evidence": ["live_token", "scripted_model"],
        "required_evidence_classes": ["live_token", "scripted_model"],
        "max_age_seconds_by_evidence_class": {"live_token": 604800, "scripted_model": 1800},
    }
    _validate_required_assertions("test", [assertion])

    assertion["max_age_seconds_by_evidence_class"] = {"live_token": 604800}
    with pytest.raises(ValueError, match="must cover every required class"):
        _validate_required_assertions("test", [assertion])


@pytest.mark.parametrize(
    ("mutator", "message"),
    [
        (lambda entry: entry.__setitem__("source", "a July canary path"), "source is derived from required_assertions"),
        (lambda entry: entry.__setitem__("level", "hermetic"), "level is derived from required_assertions"),
        (lambda entry: entry.__setitem__("required_assertions", []), "required_assertions must be a non-empty list"),
        (
            lambda entry: entry["required_assertions"][0].__setitem__("acceptable_evidence", ["screenshot"]),
            "acceptable_evidence is invalid",
        ),
    ],
)
def test_proof_backed_operation_evidence_rejects_hand_written_evidence(mutator, message):
    item = _manifest_item()
    mutator(_proof_backed(item))

    with pytest.raises(ValueError, match=message):
        _validate_operation_evidence(item)


def test_required_assertions_cannot_back_an_unimplemented_operation():
    item = _manifest_item()
    item["steer_active_turn"] = False
    entry = _proof_backed(item, "steer_active_turn")
    entry["disposition"] = "not_implemented"

    with pytest.raises(ValueError, match="only prove an implemented operation"):
        _validate_operation_evidence(item)


@pytest.mark.parametrize(
    ("provider", "transport", "control_plane"),
    [
        ("codex", ManagedSessionTransport.CODEX_APP_SERVER, "codex_bridge"),
        ("claude", ManagedSessionTransport.CLAUDE_CHANNEL_BRIDGE, "claude_channel_bridge"),
        ("opencode", ManagedSessionTransport.OPENCODE_SERVER_BRIDGE, "opencode_server_bridge"),
        ("antigravity", ManagedSessionTransport.ANTIGRAVITY_HOOK_INBOX, "antigravity_hook_inbox"),
    ],
)
def test_provider_contract_maps_transport_and_control_plane(provider, transport, control_plane):
    contract = contract_for_provider(provider)

    assert contract is not None
    assert contract.managed_transport == transport
    assert contract.control_plane == control_plane
    assert control_plane_for_provider(provider) == control_plane
    assert ManagedSessionTransport.for_provider(provider) == transport
    assert managed_transport_for_control_plane(control_plane) == transport


def test_codex_contract_keeps_helm_and_console_controls():
    codex = contract_for_provider("codex")

    assert codex is not None
    assert codex.launch_local is True
    assert codex.run_once is True
    assert codex.send_input is True
    assert codex.interrupt is True
    assert codex.steer_active_turn is True
    assert codex.answer_pause is True
    assert codex.turn_start is True
    assert codex.machine_control_supports == (
        "codex.send",
        "codex.interrupt",
        "codex.steer",
        "codex.answer_pause",
        "codex.run_once",
        "codex.resume_run_once",
        "codex.turn_start",
        "codex.turn_steer",
        "codex.turn_interrupt",
        "codex.invocation_close",
    )
    assert codex.machine_control_operations == (
        "send",
        "interrupt",
        "steer",
        "answer_pause",
        "run_once",
        "resume_run_once",
        "turn_start",
        "turn_steer",
        "turn_interrupt",
        "invocation_close",
    )
    # Antigravity joined on 2026-08-20 with a live-token canary that drives the
    # Console adapter's own argv, so this set is derived, not curated.
    assert run_once_supported_providers() == frozenset({"codex"})


def test_launch_tier_providers_advertise_remote_pause_answering():
    supports_by_provider = {contract.provider: set(contract.machine_control_supports) for contract in all_managed_provider_contracts()}

    assert "codex.answer_pause" in supports_by_provider["codex"]
    assert "claude.answer_pause" in supports_by_provider["claude"]
    assert "opencode.answer_pause" in supports_by_provider["opencode"]
    assert "antigravity.answer_pause" in supports_by_provider["antigravity"]


def test_claude_contract_is_first_class_channel_control_provider():
    claude = contract_for_provider("claude")

    assert claude is not None
    assert claude.launch_local is True
    assert claude.send_input is True
    assert claude.interrupt is True
    assert claude.steer_active_turn is True
    assert claude.answer_pause is True
    steer = claude.operation_evidence_for("steer_active_turn")
    assert steer["disposition"] == "implemented"
    assert [item["id"] for item in steer["required_assertions"]] == ["claude_helm_steer_active"]
    assert claude.can_resume is True
    assert claude.machine_control_supports == (
        "claude.send",
        "claude.interrupt",
        "claude.steer",
        "claude.terminate",
        "claude.answer_pause",
        "claude.turn_start",
        "claude.turn_interrupt",
        "claude.turn_steer",
        "claude.invocation_close",
    )


def test_opencode_contract_is_server_bridge_control_provider_with_active_turn_steer():
    opencode = contract_for_provider("opencode")

    assert opencode is not None
    assert opencode.launch_local is True
    assert opencode.send_input is True
    assert opencode.interrupt is True
    assert opencode.steer_active_turn is True
    assert opencode.answer_pause is True
    assert opencode.reattach is True
    assert opencode.can_resume is True
    assert opencode.turn_start is True
    assert opencode.operation_evidence_for("terminate")["level"] == "live_token"
    assert opencode.machine_control_supports == (
        "opencode.send",
        "opencode.interrupt",
        "opencode.steer",
        "opencode.answer_pause",
        "opencode.terminate",
        "opencode.turn_start",
        "opencode.turn_interrupt",
        "opencode.turn_steer",
    )
    assert opencode.connection_capabilities == {
        "can_send_input": 1,
        "can_interrupt": 1,
        "can_terminate": 1,
        "can_tail_output": 1,
        "can_resume": 1,
    }


def test_antigravity_contract_serves_hook_send_and_acp_console_turns():
    """Antigravity routes send through the hook inbox, and nothing else.

    Until 2026-07-31 this declared send_input: true and advertised
    antigravity.send, which the engine published whenever `agy` was on PATH and
    then refused before dispatch -- the machines API listed a control that
    always failed. The fix then was to stop advertising it. The fix now is that
    it is genuinely routed: the hook-inbox injection is proven live, and what
    keeps the advertisement honest is a per-session gate on observed hook
    readiness: a session whose hook is unregistered or has not fired is not
    controllable.
    """

    provider = "antigravity"
    contract = contract_for_provider(provider)

    assert contract is not None
    assert contract.launch_local is True
    assert contract.send_input is True
    # `interrupt` is the Console interrupt (antigravity.turn_interrupt); the Helm
    # live-control sibling `antigravity.interrupt` stays unadvertised, so
    # can_interrupt below stays 0.
    assert contract.interrupt is True
    assert contract.steer_active_turn is True
    # Console agy asks ask_question as an ACP elicitation the engine answers.
    assert contract.answer_pause is True
    assert contract.operation_evidence_for("answer_pause")["disposition"] == "implemented"
    assert contract.tail_output is True
    assert contract.runtime_phase is True
    assert contract.transcript_binding is True
    send_evidence = contract.operation_evidence_for("send_input")
    assert send_evidence["disposition"] == "implemented"
    assert send_evidence["level"] == "live_token"
    assert contract.operation_evidence_for("steer_active_turn")["level"] == "scripted_model"
    # Console is served through one `agy acp` process per turn: it needs no
    # hook, so it works under either credential authority.
    assert contract.console_adapter == "antigravity_acp"
    assert contract.support_tier == "launch"
    assert contract.turn_start is True
    turn_start_evidence = contract.operation_evidence_for("turn_start")
    assert turn_start_evidence["disposition"] == "implemented"
    # Hermetic until the live receipt: the engine adapter is driven against a
    # scripted fake agy; the real-agy canary reads the adapter's argv from the
    # engine and drives the same ACP exchange.
    assert turn_start_evidence["level"] == "scripted_model"
    assert turn_start_evidence["owner_action"]
    assert contract.machine_control_supports == (
        "antigravity.send",
        "antigravity.steer",
        "antigravity.interrupt",
        "antigravity.terminate",
        "antigravity.turn_start",
        "antigravity.turn_steer",
        "antigravity.turn_interrupt",
        "antigravity.answer_pause",
    )
    assert contract.connection_capabilities == {
        "can_send_input": 1,
        "can_interrupt": 1,
        "can_terminate": 1,
        "can_tail_output": 1,
        # Helm resumes its own conversation (`agy --conversation <full id>`).
        "can_resume": 1,
    }


def test_control_plane_aliases_are_explicit_contract_not_scattered_literals():
    codex = contract_for_control_plane("codex_app_server")

    assert codex is not None
    assert codex.provider == "codex"
    assert provider_for_control_plane("codex_app_server") == "codex"
    assert "codex_app_server" in steer_control_planes()
    assert "claude_channel_bridge" in steer_control_planes()
    assert "opencode_server_bridge" in steer_control_planes()
    assert "opencode_process" not in steer_control_planes()
    assert "antigravity_hook_inbox" in steer_control_planes()
    assert "antigravity_process" not in steer_control_planes()
    assert managed_transport_for_control_plane("opencode_process") == ManagedSessionTransport.OPENCODE_PROCESS
    assert provider_for_control_plane("opencode_process") == "opencode"
    assert managed_transport_for_control_plane("antigravity_process") == ManagedSessionTransport.ANTIGRAVITY_PROCESS
    assert provider_for_control_plane("antigravity_process") == "antigravity"
    assert "opencode_process" not in managed_launch_control_planes()
    assert "antigravity_process" not in managed_launch_control_planes()
    assert "antigravity_hook_inbox" in managed_launch_control_planes()


def test_codex_exec_is_direct_one_shot_control_not_a_steer_alias():
    assert contract_for_control_plane("codex_exec") is None
    assert managed_transport_for_control_plane("codex_exec") is None
    assert provider_for_control_plane("codex_exec") is None
    assert "codex_exec" in direct_machine_control_planes()
    assert "codex_exec" not in steer_control_planes()
    assert "codex_exec" not in managed_launch_control_planes()


@pytest.mark.parametrize(
    ("provider", "command_type", "capability"),
    [
        ("codex", "session.send_text", "codex.send"),
        ("codex", "session.interrupt", "codex.interrupt"),
        ("codex", "session.steer_text", "codex.steer"),
        ("codex", "session.answer_pause", "codex.answer_pause"),
        ("codex", "session.terminate", None),
        ("codex", "session.run_once", "codex.run_once"),
        ("cursor", "session.turn.start", "cursor.turn_start"),
        ("cursor", "session.turn.interrupt", "cursor.turn_interrupt"),
        ("claude", "session.send_text", "claude.send"),
        ("claude", "session.interrupt", "claude.interrupt"),
        ("claude", "session.steer_text", "claude.steer"),
        ("claude", "session.answer_pause", "claude.answer_pause"),
        ("claude", "session.terminate", "claude.terminate"),
        ("claude", "session.run_once", None),
        ("claude", "session.turn.start", "claude.turn_start"),
        ("claude", "session.turn.interrupt", "claude.turn_interrupt"),
        ("opencode", "session.send_text", "opencode.send"),
        ("opencode", "session.interrupt", "opencode.interrupt"),
        ("opencode", "session.steer_text", "opencode.steer"),
        ("opencode", "session.answer_pause", "opencode.answer_pause"),
        ("opencode", "session.terminate", "opencode.terminate"),
        ("opencode", "session.turn.start", "opencode.turn_start"),
        ("opencode", "session.turn.interrupt", "opencode.turn_interrupt"),
        ("opencode", "session.turn.steer", "opencode.turn_steer"),
        ("pi", "session.turn.start", "pi.turn_start"),
        ("pi", "session.turn.interrupt", "pi.turn_interrupt"),
        ("omp", "session.turn.start", "omp.turn_start"),
        ("omp", "session.turn.interrupt", "omp.turn_interrupt"),
        # Antigravity grants send, steer, interrupt and terminate (steps 3 and 4
        # of antigravity-parity.md), and answer_pause: a Console agy asks its
        # questions as ACP elicitation/create requests the engine answers.
        ("antigravity", "session.send_text", "antigravity.send"),
        ("antigravity", "session.interrupt", "antigravity.interrupt"),
        ("antigravity", "session.steer_text", "antigravity.steer"),
        ("antigravity", "session.answer_pause", "antigravity.answer_pause"),
        ("antigravity", "session.terminate", "antigravity.terminate"),
        ("antigravity", "session.turn.interrupt", "antigravity.turn_interrupt"),
        ("antigravity", "session.turn.steer", "antigravity.turn_steer"),
    ],
)
def test_machine_control_capability_for_command_uses_provider_contract(provider, command_type, capability):
    assert machine_control_capability_for_command(provider, command_type) == capability


def test_machine_control_command_projection_is_manifest_backed_for_every_provider():
    command_by_operation = {
        "send": "session.send_text",
        "interrupt": "session.interrupt",
        "steer": "session.steer_text",
        "answer_pause": "session.answer_pause",
        "terminate": "session.terminate",
        "run_once": "session.run_once",
        "turn_start": "session.turn.start",
        "turn_interrupt": "session.turn.interrupt",
        "turn_steer": "session.turn.steer",
    }
    extra_operations = {"resume_run_once", "invocation_close"}

    for contract in all_managed_provider_contracts():
        supports = set(contract.machine_control_supports)
        for operation, command_type in command_by_operation.items():
            capability = f"{contract.provider}.{operation}"
            assert machine_control_capability_for_command(contract.provider, command_type) == (
                capability if capability in supports else None
            )

        for support in supports:
            provider, operation = support.split(".", 1)
            assert provider == contract.provider
            assert operation in command_by_operation or operation in extra_operations

    # can_resume remains a local Helm/reattach fact. Provider-facing
    # session.launch / *.continue machine supports are intentionally gone;
    # Console resume still uses *.resume_run_once when run_once is supported.
    for contract in all_managed_provider_contracts():
        assert f"{contract.provider}.launch" not in contract.machine_control_supports
        assert f"{contract.provider}.continue" not in contract.machine_control_supports
        if contract.can_resume and contract.run_once:
            assert f"{contract.provider}.resume_run_once" in contract.machine_control_supports
    assert run_once_supported_providers() == frozenset(
        contract.provider for contract in all_managed_provider_contracts() if contract.run_once
    )


def test_machine_control_operations_by_provider_projects_live_supports():
    assert machine_control_operations_by_provider(
        [
            "claude.launch",
            "claude.steer",
            "codex.send",
            "codex.answer_pause",
            "codex.launch",
            "codex.run_once",
            "opencode.terminate",
            "claude.answer_pause",
            "unknown.launch",
        ],
        connected=True,
    ) == {
        "codex": ("send", "answer_pause", "run_once"),
        "claude": ("steer", "answer_pause"),
        "opencode": ("terminate",),
    }


def test_machine_control_operations_by_provider_requires_connected_channel():
    assert machine_control_operations_by_provider(["codex.launch", "antigravity.send"], connected=False) == {}


@pytest.mark.parametrize(
    ("mutator", "message"),
    [
        (lambda item: item["machine_control_supports"].__setitem__(0, "send"), "must be provider.operation"),
        (lambda item: item["machine_control_supports"].__setitem__(0, "other.send"), "must use provider prefix test"),
        (lambda item: item["machine_control_supports"].__setitem__(0, "test.made_up"), "unknown operation 'made_up'"),
        (
            lambda item: (
                item.__setitem__("answer_pause", False),
                item["machine_control_supports"].append("test.answer_pause"),
            ),
            "requires answer_pause=true",
        ),
        (
            lambda item: (
                item.__setitem__("run_once", True),
                item.__setitem__("can_resume", False),
                item["machine_control_supports"].append("test.resume_run_once"),
            ),
            "requires can_resume=true",
        ),
    ],
)
def test_machine_control_support_validation_rejects_non_executable_tokens(mutator, message):
    item = _manifest_item()
    item["can_resume"] = True
    item["machine_control_supports"] = ["test.send"]
    mutator(item)

    with pytest.raises(ValueError, match=message):
        _validate_machine_control_supports(item)


@pytest.mark.parametrize("provider", ("claude", "codex", "omp"))
def test_invocation_close_support_is_limited_to_console_adapters(provider):
    item = {
        "provider": provider,
        "turn_start": True,
        "machine_control_supports": [f"{provider}.invocation_close"],
    }
    _validate_machine_control_supports(item)

    with pytest.raises(ValueError, match="only supported for claude, codex, and omp"):
        _validate_machine_control_supports(
            {
                "provider": "opencode",
                "turn_start": True,
                "machine_control_supports": ["opencode.invocation_close"],
            }
        )


def test_provider_cli_discovery_contract_comes_from_managed_provider_manifest():
    assert PROVIDER_CLI_BINARY_BY_PROVIDER == {
        "codex": "codex",
        "claude": "claude",
        "opencode": "opencode",
        "antigravity": "agy",
        "cursor": "cursor-agent",
        "pi": "pi",
        "omp": "omp",
    }
    assert PROVIDER_CLI_ENV_BY_PROVIDER == {
        "codex": "LONGHOUSE_CODEX_BIN",
        "claude": "LONGHOUSE_CLAUDE_BIN",
        "opencode": "LONGHOUSE_OPENCODE_BIN",
        "antigravity": "LONGHOUSE_ANTIGRAVITY_BIN",
        "cursor": "LONGHOUSE_CURSOR_BIN",
        "pi": "LONGHOUSE_PI_BIN",
        "omp": "LONGHOUSE_OMP_BIN",
    }


def test_agents_service_package_imports_without_database_url():
    """Regression: remote-only CLI launchers (``longhouse cursor``) run with no
    local ``DATABASE_URL``. The ``zerg.services.agents`` package init must not
    eagerly import DB-bound submodules (``store``/``schema``/``helpers``), and
    the Pydantic wire-contract models must import without triggering
    ``zerg.database`` config validation. Verified in a clean subprocess so the
    test process's own env cannot mask the regression.
    """
    import subprocess
    import sys

    code = (
        "from zerg.services.agents.models import EventIngest, SessionIngest; "
        "from zerg.services.agents import SessionIngest as S2, IngestResult; "
        "from zerg.services.cursor_transcript import decode_store_db; "
        "print('IMPORT_OK')"
    )
    repo_root = Path(__file__).resolve().parents[2]
    server_root = repo_root / "server"
    env = {k: v for k, v in os.environ.items() if k not in {"DATABASE_URL", "FERNET_SECRET"}}
    # Sanity: confirm the variables really are absent in the child.
    env.pop("DATABASE_URL", None)
    env.pop("FERNET_SECRET", None)
    result = subprocess.run(
        [sys.executable, "-c", code],
        cwd=str(server_root),
        env=env,
        capture_output=True,
        text=True,
        timeout=60,
    )
    assert result.returncode == 0, f"agents package import failed without DATABASE_URL:\nSTDOUT:\n{result.stdout}\nSTDERR:\n{result.stderr}"
    assert "IMPORT_OK" in result.stdout


def test_factory_provider_set_is_derived_from_the_contract_not_hand_maintained() -> None:
    """A provider in the contract is automatically in the factory.

    Cursor shipped as a first-tier provider while remaining invisible to the
    release factory because four separate lanes each carried their own
    hand-maintained provider tuple. The contract is now the single authority, so
    a new provider cannot ship without entering every lane.
    """

    from zerg.provider_contract.managed_provider_contracts import all_managed_provider_contracts
    from zerg.provider_contract.managed_provider_contracts import factory_provider_names

    contracts = all_managed_provider_contracts()
    every_provider = tuple(sorted(contract.provider for contract in contracts))
    launch_only = tuple(sorted(contract.provider for contract in contracts if contract.support_tier == "launch"))

    assert factory_provider_names(include_maintenance=True) == every_provider
    assert factory_provider_names() == launch_only
    assert "cursor" in factory_provider_names()
    # Antigravity is launch tier, so it is in the control-proof lanes rather
    # than only the ingest ones. The derivation is what this test guards:
    # changing the tier in the contract moves it without any lane keeping its
    # own hand-maintained tuple.
    assert "antigravity" in factory_provider_names()


def test_every_contract_provider_resolves_a_harness_adapter() -> None:
    from zerg.qa.provider_adapters import load_all
    from zerg.qa.universal_agent_harness import ADAPTER_CLASS_BY_PROVIDER
    from zerg.qa.universal_agent_harness import SUPPORTED_PROVIDERS
    from zerg.qa.universal_agent_harness import provider_configs
    from zerg.provider_contract.managed_provider_contracts import all_managed_provider_contracts
    from zerg.provider_contract.managed_provider_contracts import factory_provider_names

    # Phase 3's extracted providers only register when their
    # module is imported -- normally forced by adapter_registry(), the real
    # production entry point. Checking ADAPTER_CLASS_BY_PROVIDER directly,
    # without going through that entry point, must force it explicitly or
    # this test's result depends on pytest's collection order (whether some
    # other test already called adapter_registry() first).
    load_all()
    contracts = {contract.provider: contract for contract in all_managed_provider_contracts()}
    expected = tuple(sorted(provider for provider in factory_provider_names(include_maintenance=True) if contracts[provider].launch_local))
    assert SUPPORTED_PROVIDERS == expected
    missing_adapters = [provider for provider in expected if provider not in ADAPTER_CLASS_BY_PROVIDER]
    assert missing_adapters == []
    assert tuple(sorted(provider_configs())) == expected


def _manifest_copy() -> dict:
    import json
    from pathlib import Path

    path = Path(__file__).resolve().parents[1] / "zerg" / "config" / "managed_provider_contracts.json"
    return json.loads(path.read_text(encoding="utf-8"))


def _provider_entry(payload: dict, provider: str) -> dict:
    return next(item for item in payload["providers"] if item["provider"] == provider)


def _cursor_entry(payload: dict) -> dict:
    return _provider_entry(payload, "cursor")


def test_operation_disposition_rejects_a_flag_that_contradicts_it() -> None:
    """The support flag and the disposition are two statements about one fact."""
    import copy

    import pytest

    from zerg.provider_contract.managed_provider_contract_manifest import validate_generated_contract_manifest

    payload = copy.deepcopy(_manifest_copy())
    # answer_pause is false for Pi (upstream absent); claiming it is implemented must fail.
    _provider_entry(payload, "pi")["operation_evidence"]["answer_pause"]["disposition"] = "implemented"
    with pytest.raises(ValueError, match="contradicts the answer_pause support flag"):
        validate_generated_contract_manifest(payload)


def test_upstream_absent_requires_a_reason_and_an_observed_version() -> None:
    """A stale absence must be re-checkable when the provider release changes."""
    import copy

    import pytest

    from zerg.provider_contract.managed_provider_contract_manifest import validate_generated_contract_manifest

    for missing in ("reason", "observed_provider_version"):
        payload = copy.deepcopy(_manifest_copy())
        _provider_entry(payload, "pi")["operation_evidence"]["answer_pause"].pop(missing)
        with pytest.raises(ValueError, match=missing):
            validate_generated_contract_manifest(payload)


def test_policy_disabled_requires_the_path_that_does_work() -> None:
    import copy

    import pytest

    from zerg.provider_contract.managed_provider_contract_manifest import validate_generated_contract_manifest

    payload = copy.deepcopy(_manifest_copy())
    _cursor_entry(payload)["operation_evidence"]["answer_pause"].pop("routed_to")
    with pytest.raises(ValueError, match="routed_to"):
        validate_generated_contract_manifest(payload)


def test_settled_dispositions_are_typed_facts_and_backlog_stays_a_gap() -> None:
    """upstream_absent and policy_disabled must not read as unfinished work.

    Declaring dispositions changes nothing unless the harness consumes them, and
    a scorecard that reports permanent facts as gaps forever becomes noise.
    """

    from zerg.qa.universal_agent_harness import STATUS_NOT_APPLICABLE
    from zerg.qa.universal_agent_harness import STATUS_UNSUPPORTED_GAP
    from zerg.qa.universal_agent_harness import YELLOW_STATUSES
    from zerg.qa.universal_agent_harness import _unsupported_action_status

    class _Action:
        action_id = "steer_active_turn"

    absent = _unsupported_action_status(
        action=_Action(),
        provider="cursor",
        support_reason="contract.steer_active_turn",
        contract_evidence={
            "disposition": "upstream_absent",
            "reason": "no mid-turn injection surface",
            "observed_provider_version": "2026.07.23-e383d2b",
        },
    )
    assert absent["status"] == STATUS_NOT_APPLICABLE
    assert absent["status"] not in YELLOW_STATUSES
    assert absent["failure_code"] is None
    assert absent["observed_provider_version"] == "2026.07.23-e383d2b"

    routed = _unsupported_action_status(
        action=_Action(),
        provider="cursor",
        support_reason="contract.answer_pause",
        contract_evidence={
            "disposition": "policy_disabled",
            "reason": "ACP would replace the stock TUI",
            "routed_to": "the pull-based pause-request API",
        },
    )
    assert routed["status"] == STATUS_NOT_APPLICABLE
    assert routed["routed_to"] == "the pull-based pause-request API"

    backlog = _unsupported_action_status(
        action=_Action(),
        provider="opencode",
        support_reason="contract.answer_pause",
        contract_evidence={"disposition": "not_implemented", "owner_action": "opencode_permission_reply_canary"},
    )
    assert backlog["status"] == STATUS_UNSUPPORTED_GAP
    assert backlog["status"] in YELLOW_STATUSES
    assert "opencode_permission_reply_canary" in backlog["next"]

    # A provider that has not migrated yet keeps the old behavior.
    unmigrated = _unsupported_action_status(
        action=_Action(),
        provider="antigravity",
        support_reason="contract.steer_active_turn",
        contract_evidence={},
    )
    assert unmigrated["status"] == STATUS_UNSUPPORTED_GAP


def test_every_provider_operation_cell_is_classified() -> None:
    """No cell may be silent about whether it is work or a fact."""
    from zerg.provider_contract.managed_provider_contract_manifest import _OPERATION_EVIDENCE_FIELDS
    from zerg.provider_contract.managed_provider_contracts import all_managed_provider_contracts

    unclassified = [
        f"{contract.provider}.{operation}"
        for contract in all_managed_provider_contracts()
        for operation in _OPERATION_EVIDENCE_FIELDS
        if not contract.operation_evidence_for(operation).get("disposition")
    ]
    assert unclassified == []


def test_outstanding_work_excludes_settled_facts_and_names_an_owner_action() -> None:
    """The backlog is a query, not a reading exercise over free-text hints."""
    from zerg.provider_contract.managed_provider_contracts import outstanding_factory_work

    work = outstanding_factory_work()
    assert work, "the query itself must return something or it is not exercised"
    for row in work:
        assert row["owner_action"], f"{row['provider']}.{row['operation']} must name the canary that closes it"

    # Settled facts are not work and must never appear here.
    operations = {(row["provider"], row["operation"]) for row in work}
    assert ("cursor", "steer_active_turn") not in operations  # upstream_absent
    assert ("cursor", "answer_pause") not in operations  # policy_disabled
    assert ("opencode", "steer_active_turn") not in operations  # upstream_absent
    assert ("claude", "run_once") not in operations  # policy_disabled


def test_outstanding_factory_work_reads_dispositions_not_reality() -> None:
    """Replaces test_launch_tier_control_backlog_is_empty (deleted 2026-07-31).

    That test asserted `outstanding_factory_work()` was empty for launch-tier
    providers. `outstanding_factory_work()` reads one field of hand-written
    YAML, so the assertion reduced to `assert yaml == yaml` -- green throughout
    the five days `longhouse cursor` could not launch, and green while managed
    Claude and Codex advertised a terminate no layer implements. Confidence
    proportional to the size of the claim, with nothing behind it.

    What is worth pinning is the function's real contract, so a future reader
    does not mistake it for evidence again.
    """

    from zerg.provider_contract.managed_provider_contracts import outstanding_factory_work
    from zerg.provider_contract.managed_provider_contracts import transcript_signal_surfaces

    surfaces = transcript_signal_surfaces()
    for row in outstanding_factory_work():
        assert set(row) >= {"provider", "operation", "support_tier"}
        if row["operation"].startswith("transcript_signal_surface:"):
            assert row["provider"] == "all"
            signal = row["operation"].removeprefix("transcript_signal_surface:")
            assert surfaces[signal]["disposition"] == "not_implemented"
            continue
        contract = contract_for_provider(row["provider"])
        assert contract is not None
        # Only `not_implemented` is backlog. policy_disabled and
        # upstream_absent are settled decisions, not work.
        if row["operation"].startswith("transcript_signal:"):
            cell = contract.transcript_signals[row["operation"].removeprefix("transcript_signal:")]
            assert cell["disposition"] == "not_implemented"
        else:
            assert contract.operation_evidence_for(row["operation"])["disposition"] == "not_implemented"


def test_support_decisions_carry_no_provider_name_checks() -> None:
    """Provider facts belong in the contract, not in the universal runner.

    The epic forbids the runner accumulating `if provider == ...` behavior,
    because each branch is a place a newly onboarded provider is silently wrong
    rather than explicitly unsupported. Cursor hit exactly that: it defaulted to
    no permission surface and no managed-session E2E because nobody added it to
    the right hardcoded set.

    Dispatching to a provider-specific canary implementation is mechanics and
    stays. Deciding what a provider *supports* is a contract fact.
    """
    import inspect

    from zerg.qa import universal_agent_harness as harness
    from zerg.provider_contract.managed_provider_contracts import managed_provider_names

    for function in (harness._action_support, harness._provider_pause_tool_name, harness.provider_configs):
        source = inspect.getsource(function)
        offenders = [provider for provider in managed_provider_names() if f'"{provider}"' in source or f"'{provider}'" in source]
        assert offenders == [], f"{function.__name__} still branches on provider name: {offenders}"


def test_contract_carries_the_facts_the_runner_used_to_hardcode() -> None:
    from zerg.qa.universal_agent_harness import SCENARIOS
    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    claude = contract_for_provider("claude")
    codex = contract_for_provider("codex")
    cursor = contract_for_provider("cursor")
    opencode = contract_for_provider("opencode")
    antigravity = contract_for_provider("antigravity")
    assert all(contract is not None for contract in (claude, codex, cursor, opencode, antigravity))

    assert claude.external_event_channel == "provider_live.claude_development_channel"
    assert cursor.external_event_channel is None
    assert claude.pause_tool_name == "AskUserQuestion"
    assert cursor.permission_prompt_surface is True
    assert antigravity.permission_prompt_surface is False
    assert codex.harness_safe_managed_session_scenarios == ("launch_managed_session", "send_receive")
    assert opencode.harness_safe_managed_session_scenarios == ("launch_managed_session", "send_receive")
    assert claude.harness_safe_managed_session_scenarios == ()
    assert cursor.harness_safe_managed_session_scenarios == ()
    assert antigravity.harness_safe_managed_session_scenarios == ()
    for contract in (claude, codex, cursor, opencode, antigravity):
        assert set(contract.harness_safe_managed_session_scenarios) <= set(SCENARIOS)


def _probe_item(**probe: object) -> dict[str, object]:
    return {"provider": "codex", "auth_probe": probe}


def test_an_implemented_auth_probe_must_actually_be_runnable() -> None:
    # Readiness only means something if a declared probe can be executed and
    # read. A probe missing its argv or its reading rule would leave the engine
    # deciding for itself what "authenticated" means, which is the drift this
    # manifest exists to prevent.
    with pytest.raises(ValueError, match="argv"):
        _validate_auth_probe(_probe_item(disposition="implemented", format="exit_code"))
    with pytest.raises(ValueError, match="argv"):
        _validate_auth_probe(_probe_item(disposition="implemented", argv=[], format="exit_code"))
    with pytest.raises(ValueError, match="format"):
        _validate_auth_probe(_probe_item(disposition="implemented", argv=["login", "status"]))
    with pytest.raises(ValueError, match="logged_in_field"):
        _validate_auth_probe(_probe_item(disposition="implemented", argv=["auth", "status"], format="json"))


def test_an_exit_code_probe_cannot_claim_to_read_fields_it_never_parses() -> None:
    # `format: exit_code` reads nothing but the status, so a plan_field there
    # would silently never populate -- a promise the UI would render as absence.
    with pytest.raises(ValueError, match="requires format json"):
        _validate_auth_probe(
            _probe_item(disposition="implemented", argv=["login", "status"], format="exit_code", plan_field="subscriptionType")
        )


def test_an_unprobed_provider_has_to_say_why() -> None:
    # The failure this guards is a provider quietly having no probe at all and
    # therefore never reporting a readiness gap. Backlog owes the observation
    # that closes it; a decision owes its reason.
    with pytest.raises(ValueError, match="owner_action"):
        _validate_auth_probe(_probe_item(disposition="not_implemented"))
    with pytest.raises(ValueError, match="reason"):
        _validate_auth_probe(_probe_item(disposition="upstream_absent"))
    with pytest.raises(ValueError, match="reason"):
        _validate_auth_probe(_probe_item(disposition="policy_disabled"))
    with pytest.raises(ValueError, match="disposition"):
        _validate_auth_probe(_probe_item(disposition="probably_fine"))
    _validate_auth_probe(_probe_item(disposition="upstream_absent", reason="the agy CLI has no auth subcommand"))


def test_a_gap_cannot_smuggle_in_a_command_nothing_will_run() -> None:
    with pytest.raises(ValueError, match="meaningless"):
        _validate_auth_probe(_probe_item(disposition="upstream_absent", reason="none", argv=["auth"]))


def test_every_provider_declares_a_readiness_probe_disposition() -> None:
    # A provider added without an auth_probe would report ready on binary
    # presence alone, which is exactly the inference this replaces.
    for item in managed_provider_contract_items():
        probe = item.get("auth_probe")
        assert probe is not None, f"{item['provider']} declares no auth_probe"
        _validate_auth_probe(item)


def test_fork_capability_reaches_the_runtime_contract():
    """A declared capability nothing loads is a gate that always refuses.

    fork_thread was added to the schema and the generated manifest before the
    runtime dataclass knew the field, so contract_for_provider("codex").fork_thread
    read False through getattr and branch availability would have been dead on
    arrival while every artifact claimed the capability was implemented.
    """

    codex = contract_for_provider("codex")
    claude = contract_for_provider("claude")
    assert codex is not None and claude is not None
    # Resume and fork are different upstream surfaces; both providers resume.
    assert codex.can_resume is True and claude.can_resume is True
    assert codex.fork_thread is True
    assert claude.fork_thread is False


def test_transcript_signals_axis_is_declared_for_every_provider_and_signal():
    """Absence is a decision: every provider declares every shared signal id."""
    from zerg.provider_contract.managed_provider_contract_manifest import TRANSCRIPT_SIGNAL_IDS

    for contract in all_managed_provider_contracts():
        assert set(contract.transcript_signals) == TRANSCRIPT_SIGNAL_IDS, contract.provider
        for signal, cell in contract.transcript_signals.items():
            assert cell["disposition"] in {"implemented", "not_implemented", "upstream_absent", "policy_disabled"}, (
                contract.provider,
                signal,
            )
    claude = contract_for_provider("claude")
    assert claude is not None
    implemented = sorted(signal for signal, cell in claude.transcript_signals.items() if cell["disposition"] == "implemented")
    assert implemented == [
        "context.compaction",
        "delegation.background",
        "delegation.scheduled",
        "delegation.spawn",
        "input.queue",
        "message.phase",
        "session.checklist",
        "session.recap",
        "session.title",
        "step.api_error",
        "step.thinking",
        "step.usage",
        "tool.intent",
        "turn.duration",
        "turn.end",
    ]
    assert claude.transcript_signals["turn.duration"]["entrypoints"] == ["cli"], "print-mode Claude never writes turn_duration"


def test_transcript_signal_cells_are_validated_strictly():
    from zerg.provider_contract.managed_provider_contract_manifest import TRANSCRIPT_SIGNAL_IDS
    from zerg.provider_contract.managed_provider_contract_manifest import _validate_transcript_signals

    def cells(**overrides: dict) -> dict:
        base = {
            signal: {"disposition": "upstream_absent", "raw_source": "none", "canary": "test_signals", "trigger": "census"}
            for signal in TRANSCRIPT_SIGNAL_IDS
        }
        base.update(overrides)
        return base

    _validate_transcript_signals({"provider": "test", "transcript_signals": cells()})
    with pytest.raises(ValueError, match="missing"):
        _validate_transcript_signals({"provider": "test", "transcript_signals": {}})
    with pytest.raises(ValueError, match="unknown keys"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{
                        "turn.duration": {
                            "disposition": "upstream_absent",
                            "raw_source": "x",
                            "canary": "c",
                            "trigger": "census",
                            "surprise": 1,
                        }
                    }
                ),
            }
        )
    with pytest.raises(ValueError, match="names no fixture"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{"turn.duration": {"disposition": "implemented", "raw_source": "x", "canary": "c", "trigger": "turn_end"}}
                ),
            }
        )
    with pytest.raises(ValueError, match="names no owner_action"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{"step.usage": {"disposition": "not_implemented", "raw_source": "x", "canary": "c", "trigger": "turn_end"}}
                ),
            }
        )
    with pytest.raises(ValueError, match="trigger"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{"step.usage": {"disposition": "upstream_absent", "raw_source": "x", "canary": "c", "trigger": "whenever"}}
                ),
            }
        )


def test_outstanding_factory_work_names_unprojected_transcript_signals():
    from zerg.provider_contract.managed_provider_contracts import outstanding_factory_work

    rows = [row for row in outstanding_factory_work() if row["operation"].startswith("transcript_signal:")]
    assert {(row["provider"], row["operation"]) for row in rows} >= {
        ("codex", "transcript_signal:session.title"),
        ("codex", "transcript_signal:input.queue"),
        ("claude", "transcript_signal:delegation.workflow"),
        ("claude", "transcript_signal:delegation.peer_message"),
        ("antigravity", "transcript_signal:session.goal"),
    }
    assert all(row["owner_action"] for row in rows), "every open signal names the work that closes it"
    assert ("antigravity", "transcript_signal:turn.end") not in {(row["provider"], row["operation"]) for row in rows}
    for provider in ("claude", "codex"):
        assert not any(
            row["provider"] == provider
            and row["operation"]
            in {
                "transcript_signal:turn.duration",
                "transcript_signal:step.usage",
                "transcript_signal:message.phase",
                "transcript_signal:step.thinking",
                "transcript_signal:turn.end",
            }
            for row in rows
        ), f"{provider} turn signals are implemented"
    for signal in (
        "step.thinking",
        "input.queue",
        "message.phase",
        "turn.end",
        "tool.intent",
        "delegation.spawn",
        "delegation.background",
        "delegation.scheduled",
    ):
        assert not any(row["provider"] == "claude" and row["operation"] == f"transcript_signal:{signal}" for row in rows), (
            f"claude {signal} is implemented"
        )


def test_live_stream_signals_are_declared_and_strictly_validated():
    from zerg.provider_contract.managed_provider_contract_manifest import _validate_live_stream_signals
    from zerg.provider_contract.managed_provider_contract_manifest import managed_provider_contract_manifest

    for item in managed_provider_contract_manifest()["providers"]:
        _validate_live_stream_signals(item)
    by_provider = {item["provider"]: item["live_stream_signals"] for item in managed_provider_contract_manifest()["providers"]}
    assert by_provider["claude"]["helm"]["live_reply_text"] == "expected"
    assert by_provider["antigravity"]["helm"]["live_reply_text"] == "expected"
    assert by_provider["cursor"]["console"]["live_reply_text"] == "known_bad"
    assert by_provider["codex"]["helm"]["live_reply_text"] == "expected"

    ok = {"live_reply_text": "expected", "source": "x"}
    _validate_live_stream_signals({"provider": "t", "live_stream_signals": {"console": ok, "helm": ok}})
    bad = [
        {},
        {"console": ok},
        {"console": ok, "helm": {**ok, "live_reply_text": "maybe"}},
        {"console": ok, "helm": {**ok, "live_reply_text": "known_bad"}},  # no reason
        {"console": ok, "helm": {**ok, "source": ""}},
        {"console": ok, "helm": {**ok, "extra": 1}},
    ]
    for signals in bad:
        with pytest.raises(ValueError):
            _validate_live_stream_signals({"provider": "t", "live_stream_signals": signals})


def test_transcript_signal_surfaces_and_usage_fields_are_declared_and_strict():
    from zerg.provider_contract.managed_provider_contract_manifest import TRANSCRIPT_SIGNAL_IDS
    from zerg.provider_contract.managed_provider_contract_manifest import STEP_USAGE_FIELD_NAMES
    from zerg.provider_contract.managed_provider_contract_manifest import _validate_transcript_signal_surfaces
    from zerg.provider_contract.managed_provider_contract_manifest import _validate_transcript_signals
    from zerg.provider_contract.managed_provider_contract_manifest import managed_provider_contract_manifest
    from zerg.provider_contract.managed_provider_contracts import outstanding_factory_work
    from zerg.provider_contract.managed_provider_contracts import transcript_signal_surfaces

    manifest = managed_provider_contract_manifest()
    surfaces = transcript_signal_surfaces()
    assert set(surfaces) == TRANSCRIPT_SIGNAL_IDS
    assert surfaces["context.compaction"]["disposition"] == "implemented"
    assert surfaces["step.usage"]["disposition"] == "implemented"

    for contract in all_managed_provider_contracts():
        usage_cell = contract.transcript_signals["step.usage"]
        if usage_cell["disposition"] == "implemented":
            fields = usage_cell.get("fields")
            assert isinstance(fields, dict) and set(fields) == set(STEP_USAGE_FIELD_NAMES), contract.provider
        else:
            assert "fields" not in usage_cell, contract.provider

    open_surfaces = {row["operation"] for row in outstanding_factory_work() if row["operation"].startswith("transcript_signal_surface:")}
    assert "transcript_signal_surface:step.api_error" not in open_surfaces
    assert "transcript_signal_surface:delegation.workflow" in open_surfaces
    assert "transcript_signal_surface:context.compaction" not in open_surfaces

    with pytest.raises(ValueError, match="transcript_signal_surfaces missing"):
        _validate_transcript_signal_surfaces({"transcript_signal_surfaces": {}}, manifest["providers"])
    with pytest.raises(ValueError, match="names no surface_proof"):
        bad_surfaces = {k: dict(v) for k, v in surfaces.items()}
        bad_surfaces["step.usage"] = {"disposition": "implemented", "consumer": "UI"}
        _validate_transcript_signal_surfaces({"transcript_signal_surfaces": bad_surfaces}, manifest["providers"])
    with pytest.raises(ValueError, match="cannot be implemented without at least one launch-tier provider"):
        bad_surfaces = {k: dict(v) for k, v in surfaces.items()}
        bad_surfaces["delegation.workflow"] = {"disposition": "implemented", "surface_proof": "tests_lite/test_x.py"}
        _validate_transcript_signal_surfaces({"transcript_signal_surfaces": bad_surfaces}, manifest["providers"])

    # step.usage fields validation
    def cells(**overrides: dict) -> dict:
        base = {
            signal: {"disposition": "upstream_absent", "raw_source": "none", "canary": "test_signals", "trigger": "census"}
            for signal in TRANSCRIPT_SIGNAL_IDS
        }
        base.update(overrides)
        return base

    valid_fields = {name: "native" for name in STEP_USAGE_FIELD_NAMES}
    with pytest.raises(ValueError, match="cannot claim native or derived"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{
                        "step.usage": {
                            "disposition": "not_implemented",
                            "raw_source": "x",
                            "canary": "c",
                            "trigger": "turn_end",
                            "owner_action": "implement",
                            "fields": valid_fields,
                        }
                    }
                ),
            }
        )

    with pytest.raises(ValueError, match="unknown"):
        _validate_transcript_signals(
            {
                "provider": "test",
                "transcript_signals": cells(
                    **{
                        "step.usage": {
                            "disposition": "implemented",
                            "raw_source": "x",
                            "canary": "c",
                            "trigger": "turn_end",
                            "fixture": "f.jsonl",
                            "fields": {**valid_fields, "magic": "native"},
                        }
                    }
                ),
            }
        )


def test_validate_signal_golden_fixtures_rejects_missing_signal_in_expected_json(tmp_path):
    import json

    from zerg.provider_contract.managed_provider_contract_manifest import TRANSCRIPT_SIGNAL_IDS
    from zerg.provider_contract.managed_provider_contract_manifest import STEP_USAGE_FIELD_NAMES
    from zerg.provider_contract.managed_provider_contract_manifest import _validate_signal_golden_fixtures

    fixture = tmp_path / "fixture.jsonl"
    fixture.write_text("{}\n", encoding="utf-8")
    expected = tmp_path / "fixture.facts.expected.json"
    expected.write_text(json.dumps({"turn.duration": [100]}), encoding="utf-8")

    signals = {
        signal: {"disposition": "upstream_absent", "raw_source": "none", "canary": "c", "trigger": "census"}
        for signal in TRANSCRIPT_SIGNAL_IDS
    }
    signals["step.usage"] = {
        "disposition": "implemented",
        "raw_source": "x",
        "canary": "c",
        "trigger": "turn_end",
        "fixture": "fixture.jsonl",
        "fields": {name: "native" for name in STEP_USAGE_FIELD_NAMES},
    }

    with pytest.raises(ValueError, match="step.usage"):
        _validate_signal_golden_fixtures(
            [{"provider": "test", "transcript_signals": signals}],
            None,
            source_root=tmp_path,
        )
