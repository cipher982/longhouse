from __future__ import annotations

import hashlib
import json
import os
import socket
import sqlite3
import subprocess
import tempfile
import threading
from http.server import BaseHTTPRequestHandler
from http.server import HTTPServer
from pathlib import Path
from types import SimpleNamespace

import pytest

from zerg.provider_contract.antigravity_hook_inbox import _ANTIGRAVITY_HOOK_SCRIPT
from zerg.qa import antigravity_conversation_reset
from zerg.qa.antigravity_conversation_reset import ISOLATED_WORKER_ENABLE_ENV
from zerg.qa.antigravity_conversation_reset import _accept_workspace_trust_if_prompted
from zerg.qa.antigravity_conversation_reset import run as run_antigravity_reset
from zerg.qa.antigravity_hook_fixture import install_hook_resolver
from zerg.qa.conversation_reset import classify_identity_transition
from zerg.qa.conversation_reset import evaluate_reset_observation
from zerg.qa.conversation_reset import execution_summary
from zerg.qa.conversation_reset import generated_fake_observation
from zerg.qa.conversation_reset import longhouse_provider_aliases
from zerg.qa.conversation_reset import longhouse_source_binding
from zerg.qa.conversation_reset import observation_exit_code
from zerg.qa.conversation_reset import observe_longhouse_tail
from zerg.qa.conversation_reset import produce_live_reset_artifact
from zerg.qa.conversation_reset import reset_artifact_env
from zerg.qa.conversation_reset import tail_sequence
from zerg.qa.conversation_reset_qualification import ASSERTIONS as QUALIFICATION_ASSERTIONS
from zerg.qa.conversation_reset_qualification import PROFILE_BY_PROVIDER
from zerg.qa.conversation_reset_qualification import _executor as qualification_executor
from zerg.qa.provider_adapters.antigravity import AntigravityHarnessAdapter
from zerg.qa.provider_adapters.claude import ClaudeCodeHarnessAdapter
from zerg.qa.provider_adapters.codex import CodexOpenAIHarnessAdapter
from zerg.qa.provider_adapters.cursor import CursorHarnessAdapter
from zerg.qa.provider_adapters.opencode import OpenCodeHarnessAdapter
from zerg.qa.provider_build_store import ProviderBuildRef
from zerg.qa.universal_agent_harness import AdapterConfig
from zerg.qa.universal_agent_harness import UniversalProviderAdapter
from zerg.qa.universal_agent_harness import run_scenario


def _build(provider: str, root: Path, *, provenance: str = "generated_fake") -> ProviderBuildRef:
    binary = root / provider
    binary.write_text("fake", encoding="utf-8")
    return ProviderBuildRef(
        provider=provider,
        version="fake-test",
        platform="darwin",
        architecture="aarch64",
        artifact_provenance=provenance,
        closure_manifest_version=2,
        closure_granularity="single_asset",
        closure_digest=f"digest-{provider}",
        build_root=root,
        entrypoint_relative=provider,
    )


def _adapter(provider: str, root: Path, *, provenance: str = "generated_fake") -> UniversalProviderAdapter:
    build = _build(provider, root, provenance=provenance)
    return UniversalProviderAdapter(
        AdapterConfig(provider=provider, binary_name=provider, binary_env=None),
        provider_bin=build.entrypoint,
        provider_build=build,
    )


def test_identity_transition_classification() -> None:
    assert classify_identity_transition("before", "after") == "rotated"
    assert classify_identity_transition("same", "same") == "reused"
    assert classify_identity_transition("before", None) == "unobserved"


def test_generated_fake_reset_oracle_accepts_eager_lazy_and_reused() -> None:
    eager = evaluate_reset_observation(generated_fake_observation("claude", allocation="eager"))
    lazy = evaluate_reset_observation(generated_fake_observation("codex", allocation="lazy"))
    reused = evaluate_reset_observation(generated_fake_observation("antigravity", allocation="not_applicable", transition="reused"))

    assert eager["status"] == "pass"
    assert lazy["status"] == "pass"
    assert reused["status"] == "pass"
    assert reused["observed_identity_transition"] == "reused"


def test_reset_oracle_reports_independent_archive_and_provider_failures() -> None:
    observation = generated_fake_observation("cursor")
    observation["archive"]["pre_reset_raw_preserved"] = False
    observation["provider_transition"]["post_reset_turn_bound_to_active_identity"] = False

    result = evaluate_reset_observation(observation)

    assert result["status"] == "fail"
    assert result["failed_assertions"] == [
        "post_reset_turn_bound_to_active_identity",
        "pre_reset_raw_preserved",
    ]


def test_reset_oracle_reports_stale_active_alias() -> None:
    observation = generated_fake_observation("claude")
    observation["longhouse"].update(
        provider_alias_ids=[observation["before"]["provider_session_id"]],
        provider_alias_matches_before=True,
        provider_alias_matches_after=False,
    )

    result = evaluate_reset_observation(observation)

    assert result["status"] == "fail"
    assert result["failed_assertions"] == ["longhouse_alias_targets_active_identity"]


def test_reset_oracle_fails_an_observed_unbound_source() -> None:
    observation = generated_fake_observation("opencode")
    observation["longhouse"]["source_binding_matches"] = False

    result = evaluate_reset_observation(observation)

    assert result["status"] == "fail"
    assert result["failed_assertions"] == ["longhouse_source_bound_to_managed_session"]


def test_generated_fake_harness_runs_reset_for_every_provider(tmp_path: Path) -> None:
    for provider in ("codex", "claude", "opencode", "antigravity", "cursor"):
        provider_root = tmp_path / "builds" / provider
        provider_root.mkdir(parents=True)
        result = run_scenario(
            _adapter(provider, provider_root),
            "conversation_reset",
            evidence_root=tmp_path / "evidence",
        )

        assert result.status == "pass"
        assert result.data is not None
        assert result.data["identity_transition"] == "rotated"
        assert (tmp_path / "evidence" / provider / "conversation_reset" / "observations" / "conversation_reset.json").is_file()


def test_reset_resume_runs_for_antigravity_now_that_it_resumes(tmp_path: Path) -> None:
    # Antigravity Helm resumes its own conversation (`agy --conversation <full id>`), so the reset-then-resume
    # scenario applies to it like the other resuming providers.
    build_root = tmp_path / "builds" / "antigravity"
    build_root.mkdir(parents=True)
    result = run_scenario(
        _adapter("antigravity", build_root),
        "conversation_reset_resume",
        evidence_root=tmp_path / "evidence",
    )

    assert result.status == "pass"
    assert result.failure_code is None


def test_real_reset_resume_fails_closed_until_targeted_live_evidence_exists(tmp_path: Path) -> None:
    build_root = tmp_path / "builds" / "claude"
    build_root.mkdir(parents=True)
    result = run_scenario(
        _adapter("claude", build_root, provenance="staged_release"),
        "conversation_reset_resume",
        evidence_root=tmp_path / "evidence",
    )

    assert result.status == "blocked"
    assert result.failure_code == "conversation_reset_resume_live_adapter_missing"


def test_tail_sequence_uses_event_order_not_json_metadata() -> None:
    marker_a = "RESET_MARKER_A"
    marker_b = "RESET_MARKER_B"
    payload = {
        "metadata": f"{marker_b} /clear {marker_a}",
        "events": [
            {"content": marker_a},
            {"content": "<command-name>/clear</command-name>"},
            {"content": marker_b},
        ],
    }

    result = tail_sequence(payload, marker_a, "/clear", marker_b)

    assert result["reset_boundary_observable"] is True
    assert result["event_indices"] == {"marker_a": 0, "reset": 1, "marker_b": 2}
    assert result["tail_marker_order"][1] == "reset"


def test_tail_sequence_recognizes_projected_reset_boundary() -> None:
    payload = {
        "events": [
            {"role": "assistant", "content": "RESET_MARKER_A"},
            {"role": "system", "content": "Conversation reset"},
            {"role": "assistant", "content": "RESET_MARKER_B"},
        ]
    }

    result = tail_sequence(payload, "RESET_MARKER_A", "/new", "RESET_MARKER_B")

    assert result["event_indices"] == {"marker_a": 0, "reset": 1, "marker_b": 2}
    assert result["tail_marker_order"][1] == "reset"


def test_the_archive_check_reads_the_served_session_from_the_enrolled_host(tmp_path: Path, monkeypatch) -> None:
    asked: list[tuple[str, str | None]] = []

    class Host(BaseHTTPRequestHandler):
        def do_GET(self) -> None:  # noqa: N802
            asked.append((self.path, self.headers.get("X-Agents-Token")))
            served = len(asked) > 1  # the first read is before the session is projected
            body = json.dumps({"events": [{"content": "MARK_A"}, {"content": "MARK_B"}]} if served else {"detail": "not found"}).encode()
            self.send_response(200 if served else 404)
            self.send_header("Content-Length", str(len(body)))
            self.end_headers()
            self.wfile.write(body)

        def log_message(self, *_args: object) -> None:
            pass

    server = HTTPServer(("127.0.0.1", 0), Host)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    machine = tmp_path / "machine"
    machine.mkdir()
    (machine / "state.json").write_text(json.dumps({"runtime_url": f"http://127.0.0.1:{server.server_port}"}))
    (machine / "device-token").write_text("device-token\n")
    monkeypatch.setenv("LONGHOUSE_HOME", str(tmp_path))
    try:
        payload = observe_longhouse_tail("s1", "MARK_A", "MARK_B", timeout=10)
    finally:
        server.shutdown()
        server.server_close()
    assert [row["content"] for row in payload["events"]] == ["MARK_A", "MARK_B"]
    assert asked == [("/api/agents/sessions/s1/tail?limit=100&roles=user,assistant,system", "device-token")] * 2


def test_execution_summary_distinguishes_completed_canary_from_semantic_failure(tmp_path: Path) -> None:
    observation = generated_fake_observation("codex")
    observation["archive"]["reset_boundary_observable"] = False
    summary = execution_summary(
        observation,
        observation_path=tmp_path / "observation.json",
        terminal_path=tmp_path / "terminal.raw",
    )

    assert summary["execution_status"] == "completed"
    assert summary["semantic_status"] == "fail"
    assert summary["failed_assertions"] == ["reset_boundary_observable"]


def test_observation_exit_code_tracks_semantic_result() -> None:
    passing = generated_fake_observation("codex")
    failing = generated_fake_observation("codex")
    failing["archive"]["reset_boundary_observable"] = False

    assert observation_exit_code(passing) == 0
    assert observation_exit_code(failing) == 1


def test_binding_queries_honor_longhouse_home(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv("LONGHOUSE_HOME", str(tmp_path))
    db = tmp_path / "agent" / "longhouse-shipper.db"
    db.parent.mkdir()
    with sqlite3.connect(db) as connection:
        connection.execute(
            """
            CREATE TABLE source_epoch_registry (
                source_epoch TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                provider_session_id TEXT,
                bound_session_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            """
        )
        connection.executemany(
            "INSERT INTO source_epoch_registry VALUES (?, 'opencode', ?, 'longhouse-1', ?, ?)",
            [
                ("epoch-a", "ses_a", "2026-08-01T00:00:00Z", "2026-08-01T00:00:00Z"),
                ("epoch-b", "ses_b", "2026-08-01T00:01:00Z", "2026-08-01T00:01:00Z"),
            ],
        )

    assert longhouse_source_binding("opencode", "ses_b") == "longhouse-1"
    assert longhouse_provider_aliases("opencode", "longhouse-1") == ("ses_a", "ses_b")


def test_binding_queries_honor_explicit_shipper_database(tmp_path: Path, monkeypatch) -> None:
    """A canary may use a retained per-run shipper DB instead of HOME state."""

    monkeypatch.setenv("LONGHOUSE_HOME", str(tmp_path / "ambient-home"))
    db = tmp_path / "retained-run" / "longhouse-shipper.db"
    db.parent.mkdir()
    with sqlite3.connect(db) as connection:
        connection.execute(
            """
            CREATE TABLE source_epoch_registry (
                source_epoch TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                provider_session_id TEXT,
                bound_session_id TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            )
            """
        )
        connection.execute(
            "INSERT INTO source_epoch_registry VALUES (?, 'cursor', ?, ?, ?, ?)",
            (
                "epoch-new",
                "cursor-new",
                "longhouse-session",
                "2026-08-03T23:00:00Z",
                "2026-08-03T23:00:00Z",
            ),
        )

    assert longhouse_source_binding("cursor", "cursor-new", shipper_db=db) == "longhouse-session"
    assert longhouse_provider_aliases("cursor", "longhouse-session", shipper_db=db) == ("cursor-new",)


def test_live_producer_does_not_reuse_a_stale_observation(tmp_path: Path, monkeypatch) -> None:
    stale = tmp_path / "20260731T000000Z" / "conversation-reset-observation.json"
    stale.parent.mkdir()
    stale.write_text("{}", encoding="utf-8")
    monkeypatch.setattr(
        "zerg.qa.conversation_reset.subprocess.run",
        lambda *_args, **_kwargs: SimpleNamespace(stdout="failed", stderr="boom", returncode=1),
    )

    produced = produce_live_reset_artifact("claude", tmp_path / "claude", tmp_path)

    assert produced is None


def test_real_build_fails_closed_without_provider_adapter(tmp_path: Path) -> None:
    build_root = tmp_path / "builds" / "claude"
    build_root.mkdir(parents=True)
    result = run_scenario(
        _adapter("claude", build_root, provenance="staged_release"),
        "conversation_reset",
        evidence_root=tmp_path / "evidence",
    )

    assert result.status == "blocked"
    assert result.failure_code == "conversation_reset_live_adapter_missing"


def test_cursor_adapter_projects_live_reset_observation(tmp_path: Path, monkeypatch) -> None:
    binary = tmp_path / "cursor-agent"
    binary.write_text(
        '#!/bin/sh\nif [ "$1" = --version ]; then echo 2026.07.23-test; exit 0; fi\nexit 2\n',
        encoding="utf-8",
    )
    binary.chmod(0o755)
    observation = generated_fake_observation("cursor")
    observation.update(
        evidence_class="live_token",
        provider_version="2026.07.23-test",
        provider_executable_identity=f"sha256:{hashlib.sha256(binary.read_bytes()).hexdigest()}",
    )
    artifact = tmp_path / "cursor-reset.json"
    artifact.write_text(json.dumps(observation), encoding="utf-8")
    monkeypatch.setenv(reset_artifact_env("cursor"), str(artifact))
    adapter = CursorHarnessAdapter(
        AdapterConfig(provider="cursor", binary_name="cursor-agent", binary_env=None),
        provider_bin=binary,
    )

    result = run_scenario(adapter, "conversation_reset", evidence_root=tmp_path / "evidence")

    assert result.status == "pass"
    assert result.data is not None
    assert result.data["synthetic"] is False
    assert result.data["operation_evidence"]["conversation_reset"]["level"] == "live_token"


@pytest.mark.parametrize(
    ("provider", "adapter_type"),
    (
        ("claude", ClaudeCodeHarnessAdapter),
        ("codex", CodexOpenAIHarnessAdapter),
        ("opencode", OpenCodeHarnessAdapter),
        ("antigravity", AntigravityHarnessAdapter),
    ),
)
def test_provider_adapter_consumes_exact_binary_live_reset_artifact(
    provider: str,
    adapter_type: type[UniversalProviderAdapter],
    tmp_path: Path,
    monkeypatch,
) -> None:
    binary = tmp_path / provider
    binary.write_text(
        '#!/bin/sh\nif [ "$1" = --version ]; then echo 1.2.3-test; exit 0; fi\nexit 2\n',
        encoding="utf-8",
    )
    binary.chmod(0o755)
    observation = generated_fake_observation(provider)
    observation.update(
        evidence_class="live_token",
        provider_version="1.2.3-test",
        provider_executable_identity=f"sha256:{hashlib.sha256(binary.read_bytes()).hexdigest()}",
    )
    artifact = tmp_path / f"{provider}-reset.json"
    artifact.write_text(json.dumps(observation), encoding="utf-8")
    monkeypatch.setenv(reset_artifact_env(provider), str(artifact))
    adapter = adapter_type(
        AdapterConfig(provider=provider, binary_name=provider, binary_env=None),
        provider_bin=binary,
    )

    result = run_scenario(adapter, "conversation_reset", evidence_root=tmp_path / "evidence")

    assert result.status == "pass"
    assert result.data is not None
    assert result.data["synthetic"] is False
    assert result.data["operation_evidence"]["conversation_reset"]["level"] == "live_token"


def test_strict_profile_executor_emits_three_independent_live_axes(tmp_path: Path, monkeypatch) -> None:
    binary = tmp_path / "claude"
    binary.write_text("exact provider bytes", encoding="utf-8")
    observation = generated_fake_observation("claude")
    observation.update(
        evidence_class="live_token",
        provider_version="2.1.219",
        provider_executable_identity=f"sha256:{hashlib.sha256(binary.read_bytes()).hexdigest()}",
    )
    artifact = tmp_path / "claude-reset.json"
    artifact.write_text(json.dumps(observation), encoding="utf-8")
    monkeypatch.setenv(reset_artifact_env("claude"), str(artifact))

    result, assertions, secrets = qualification_executor("claude", binary, tmp_path / "evidence")

    assert result["status"] == "pass"
    assert tuple(item.assertion_id for item in assertions) == QUALIFICATION_ASSERTIONS
    assert {item.outcome.value for item in assertions} == {"pass"}
    assert {item.evidence_class.value for item in assertions} == {"live_token"}
    assert secrets == ()
    assert PROFILE_BY_PROVIDER["claude"] == "claude_conversation_reset_v1"


def test_strict_profile_reports_stale_longhouse_alias_independently(tmp_path: Path, monkeypatch) -> None:
    binary = tmp_path / "claude"
    binary.write_text("exact provider bytes", encoding="utf-8")
    observation = generated_fake_observation("claude")
    observation.update(
        evidence_class="live_token",
        provider_version="2.1.219",
        provider_executable_identity=f"sha256:{hashlib.sha256(binary.read_bytes()).hexdigest()}",
    )
    observation["longhouse"].update(
        provider_alias_ids=[observation["before"]["provider_session_id"]],
        provider_alias_matches_before=True,
        provider_alias_matches_after=False,
    )
    artifact = tmp_path / "claude-reset-stale-alias.json"
    artifact.write_text(json.dumps(observation), encoding="utf-8")
    monkeypatch.setenv(reset_artifact_env("claude"), str(artifact))

    result, assertions, _secrets = qualification_executor("claude", binary, tmp_path / "evidence")

    assert result["status"] == "fail"
    assert [item.outcome.value for item in assertions] == ["pass", "pass", "semantic_fail"]


def test_antigravity_reset_resumes_via_the_launcher_without_inheriting_an_owner(tmp_path: Path, monkeypatch) -> None:
    monkeypatch.setenv(ISOLATED_WORKER_ENABLE_ENV, "1")
    for key in ("LONGHOUSE_MANAGED_SESSION_ID", "LONGHOUSE_MANAGED_PROVIDER", "LONGHOUSE_RUN_ID"):
        monkeypatch.setenv(key, "other-owner")
    provider = tmp_path / "agy"
    provider.write_text("#!/bin/sh\necho fixture-version\n", encoding="utf-8")
    provider.chmod(0o700)
    args = antigravity_conversation_reset.build_parser().parse_args(
        ["--provider-bin", str(provider), "--longhouse-session-id", "factory-session", "--artifact-root", str(tmp_path)]
    )

    def observe(**kwargs):
        assert kwargs["argv"] == [
            "longhouse",
            "antigravity",
            "--antigravity-bin",
            str(provider.resolve()),
            "--resume-session",
            "factory-session",
        ]
        assert not {"LONGHOUSE_MANAGED_SESSION_ID", "LONGHOUSE_MANAGED_PROVIDER", "LONGHOUSE_RUN_ID"} & kwargs["env"].keys()
        raise RuntimeError("observed managed launch")

    monkeypatch.setattr(antigravity_conversation_reset.ProviderPtySession, "start", observe)
    with pytest.raises(RuntimeError, match="observed managed launch"):
        run_antigravity_reset(args)


def test_antigravity_live_reset_fails_closed_outside_isolated_worker(monkeypatch) -> None:
    monkeypatch.delenv(ISOLATED_WORKER_ENABLE_ENV, raising=False)

    with pytest.raises(RuntimeError, match="isolated unwatched worker"):
        run_antigravity_reset(SimpleNamespace(longhouse_session_id="factory-session"))


def test_antigravity_live_reset_accepts_workspace_trust_prompt(tmp_path: Path) -> None:
    terminal = tmp_path / "terminal.raw"
    terminal.write_text("Do you trust the contents of this project?", encoding="utf-8")
    submitted: list[str] = []
    session = SimpleNamespace(submit_line=submitted.append, alive=lambda: True)

    assert _accept_workspace_trust_if_prompted(session, terminal, timeout=1.0) is True
    assert submitted == [""]


def test_antigravity_hook_keeps_provider_running_when_local_hook_fails(tmp_path: Path) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    transcript = tmp_path / "conversation.json"
    transcript.write_text("{}", encoding="utf-8")
    env = os.environ.copy()
    env["LONGHOUSE_MANAGED_SESSION_ID"] = "11111111-1111-4111-8111-111111111111"
    env["LONGHOUSE_MANAGED_PROVIDER"] = "antigravity"
    env["LONGHOUSE_HOME"] = str(tmp_path)
    env["LONGHOUSE_HOOK_PYTHON"] = str(tmp_path / "missing-python")

    completed = subprocess.run(
        [str(script), "Stop"],
        input=json.dumps(
            {
                "conversationId": "22222222-2222-4222-8222-222222222222",
                "transcriptPath": str(transcript),
                "workspacePaths": [str(tmp_path)],
                "fullyIdle": True,
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )

    assert completed.returncode == 0
    assert "continuing provider execution" in completed.stderr


_HOOK_SESSION = "11111111-1111-4111-8111-111111111111"


def _antigravity_hook_env(root: Path, session_id: str | None = _HOOK_SESSION) -> dict[str, str]:
    resolver = install_hook_resolver(root / "test-engine", session_id)
    return {
        **os.environ,
        "PATH": f"{resolver}{os.pathsep}{os.environ['PATH']}",
        "LONGHOUSE_HOME": str(root),
        "LONGHOUSE_MANAGED_PROVIDER": "antigravity",
        "LONGHOUSE_MANAGED_SESSION_ID": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    }


def test_antigravity_stop_with_background_tasks_still_running_ends_the_turn(tmp_path: Path) -> None:
    """agy's Stop says fullyIdle false while a background shell runs; the turn is still over."""
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    transcript = tmp_path / "conversation.json"
    transcript.write_text("{}", encoding="utf-8")
    env = _antigravity_hook_env(tmp_path)

    completed = subprocess.run(
        [str(script), "Stop"],
        input=json.dumps(
            {
                "conversationId": "22222222-2222-4222-8222-222222222222",
                "transcriptPath": str(transcript),
                "workspacePaths": [str(tmp_path)],
                "fullyIdle": False,
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr
    [outbox] = list((tmp_path / "agent" / "outbox").glob("prs.*.json"))
    assert json.loads(outbox.read_text())["state"] == "idle"
    [state_file] = list(tmp_path.rglob(f"{_HOOK_SESSION}.json"))
    state = json.loads(state_file.read_text())
    assert state["state"] == "idle"
    assert state["last_hook_event"] == "Stop"


def test_antigravity_hook_uses_verified_channel_for_managed_binding_intent(tmp_path: Path) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    transcript = tmp_path / "conversation.json"
    transcript.write_text("{}", encoding="utf-8")
    env = _antigravity_hook_env(tmp_path)

    completed = subprocess.run(
        [str(script), "Stop"],
        input=json.dumps(
            {
                "conversationId": "22222222-2222-4222-8222-222222222222",
                "transcriptPath": str(transcript),
                "workspacePaths": [str(tmp_path)],
                "fullyIdle": True,
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr
    outbox = list((tmp_path / "agent" / "outbox").glob("prs.*.json"))
    assert len(outbox) == 1
    payload = json.loads(outbox[0].read_text())
    assert payload["control_path"] == "managed"
    assert payload["session_id"] == _HOOK_SESSION
    assert payload["session_id"] != env["LONGHOUSE_MANAGED_SESSION_ID"]


def test_antigravity_stop_mirror_hint_keeps_wake_and_binding_on_canonical_source(tmp_path: Path) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(_ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)), encoding="utf-8")
    script.chmod(0o755)
    conversation_id = "22222222-2222-4222-8222-222222222222"
    transcript = tmp_path / "brain" / conversation_id / ".system_generated" / "logs" / "transcript_full.jsonl"
    transcript.parent.mkdir(parents=True)
    transcript.write_bytes(b"canonical snapshot\n")
    mirror = transcript.with_name("transcript.jsonl")
    mirror_bytes = b"truncated summary with distinct tool argument bytes\n"
    mirror.write_bytes(mirror_bytes)
    # Unix socket paths have a short platform limit; keep the hook home separate
    # from pytest's potentially long transcript fixture path.
    with tempfile.TemporaryDirectory(prefix="lh-agy-") as home:
        agent = Path(home) / "agent"
        agent.mkdir()
        env = _antigravity_hook_env(Path(home))
        env["LONGHOUSE_ANTIGRAVITY_STATE_DIR"] = str(Path(home) / "sessions")
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.bind(str(agent / "transcript-wake.sock"))
            listener.listen(1)
            listener.settimeout(2)
            completed = subprocess.run(
                [str(script), "Stop"],
                input=json.dumps({"conversationId": conversation_id, "transcriptPath": str(mirror), "fullyIdle": True}),
                text=True,
                capture_output=True,
                env=env,
                check=False,
            )
            assert completed.returncode == 0, completed.stderr
            stream, _ = listener.accept()
            with stream:
                received = bytearray()
                while chunk := stream.recv(4096):
                    received.extend(chunk)
            wake = json.loads(received)
        assert wake["path"] == str(transcript)
        assert wake["file_len_hint"] == transcript.stat().st_size
        payload = json.loads(next((agent / "outbox").glob("prs.*.json")).read_text())
        assert payload["transcript_path"] == str(transcript)
        state = json.loads((Path(home) / "sessions" / f"{_HOOK_SESSION}.json").read_text())
        assert state["transcript_path"] == str(transcript)
        assert mirror.read_bytes() == mirror_bytes


@pytest.mark.parametrize("parent_provider", ["claude", "antigravity"])
def test_antigravity_hook_ignores_unverified_inherited_identity(tmp_path: Path, parent_provider: str) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    transcript = tmp_path / "conversation.json"
    transcript.write_text("{}", encoding="utf-8")
    conversation_id = "22222222-2222-4222-8222-222222222222"
    env = _antigravity_hook_env(tmp_path, None)
    env["LONGHOUSE_MANAGED_PROVIDER"] = parent_provider

    completed = subprocess.run(
        [str(script), "Stop"],
        input=json.dumps(
            {
                "conversationId": conversation_id,
                "transcriptPath": str(transcript),
                "workspacePaths": [str(tmp_path)],
                "fullyIdle": True,
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )

    assert completed.returncode == 0
    state = json.loads((tmp_path / "managed-local" / "antigravity" / "sessions" / f"{conversation_id}.json").read_text())
    assert state["session_id"] == conversation_id
    [outbox] = (tmp_path / "agent" / "outbox").glob("prs.*.json")
    assert json.loads(outbox.read_text())["control_path"] == "unmanaged"


def test_antigravity_hook_skips_managed_state_in_acp_console_mode(tmp_path: Path) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    transcript = tmp_path / "brain" / "22222222-2222-4222-8222-222222222222" / ".system_generated" / "logs" / "transcript_full.jsonl"
    transcript.parent.mkdir(parents=True)
    transcript.write_text("{}\n", encoding="utf-8")
    env = _antigravity_hook_env(tmp_path)
    env["LONGHOUSE_ANTIGRAVITY_ACP_MODE"] = "1"

    completed = subprocess.run(
        [str(script), "PreInvocation"],
        input=json.dumps(
            {
                "conversationId": "22222222-2222-4222-8222-222222222222",
                "transcriptPath": str(transcript),
                "workspacePaths": [str(tmp_path)],
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )

    assert completed.returncode == 0, completed.stderr
    assert json.loads(completed.stdout) == {"injectSteps": []}
    assert list((tmp_path / "agent" / "outbox").glob("prs.*.json")) == []
    assert list((tmp_path / "managed-local" / "antigravity" / "sessions").glob("*.json")) == []


def test_antigravity_hook_does_not_let_swarm_worker_hijack_bound_helm_session(tmp_path: Path) -> None:
    script = tmp_path / "hook.sh"
    script.write_text(
        _ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(tmp_path)),
        encoding="utf-8",
    )
    script.chmod(0o755)
    managed_session_id = "11111111-1111-4111-8111-111111111111"
    primary_conversation_id = "22222222-2222-4222-8222-222222222222"
    worker_conversation_id = "33333333-3333-4333-8333-333333333333"
    primary_transcript = tmp_path / "brain" / primary_conversation_id / ".system_generated" / "logs" / "transcript_full.jsonl"
    worker_transcript = tmp_path / "brain" / worker_conversation_id / ".system_generated" / "logs" / "transcript_full.jsonl"
    primary_transcript.parent.mkdir(parents=True)
    worker_transcript.parent.mkdir(parents=True)
    primary_transcript.write_text("{}\n", encoding="utf-8")
    worker_transcript.write_text("{}\n", encoding="utf-8")
    state_dir = tmp_path / "managed-local" / "antigravity" / "sessions"
    inbox_dir = tmp_path / "managed-local" / "antigravity" / "inbox" / managed_session_id
    inbox_dir.mkdir(parents=True)
    inbox_dir.chmod(0o700)
    pending_msg = inbox_dir / "msg-0001.json"
    pending_msg.write_text(json.dumps({"id": "msg-1", "text": "coordinator only", "intent": "send"}), encoding="utf-8")
    pending_msg.chmod(0o600)

    env = _antigravity_hook_env(tmp_path, managed_session_id)

    # First hook binds the Helm session to its primary conversation id.
    first = subprocess.run(
        [str(script), "SessionStart"],
        input=json.dumps(
            {
                "conversationId": primary_conversation_id,
                "transcriptPath": str(primary_transcript),
                "workspacePaths": [str(tmp_path)],
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )
    assert first.returncode == 0, first.stderr

    # A swarm worker inherits the same env but has its own conversationId.
    worker = subprocess.run(
        [str(script), "PreInvocation"],
        input=json.dumps(
            {
                "conversationId": worker_conversation_id,
                "transcriptPath": str(worker_transcript),
                "workspacePaths": [str(tmp_path)],
            }
        ),
        text=True,
        capture_output=True,
        env=env,
        check=False,
    )
    assert worker.returncode == 0, worker.stderr
    # Worker must NOT claim the coordinator's inbox message.
    assert json.loads(worker.stdout) == {"injectSteps": []}
    assert pending_msg.exists()

    # Coordinator state file must remain bound to the primary conversation.
    managed_state = json.loads((state_dir / f"{managed_session_id}.json").read_text(encoding="utf-8"))
    assert managed_state["conversation_id"] == primary_conversation_id
    assert managed_state["transcript_path"] == str(primary_transcript)

    # Worker presence must be recorded under its own unmanaged conversation id.
    worker_state = json.loads((state_dir / f"{worker_conversation_id}.json").read_text(encoding="utf-8"))
    assert worker_state["session_id"] == worker_conversation_id
    outbox_payloads = [json.loads(p.read_text(encoding="utf-8")) for p in (tmp_path / "agent" / "outbox").glob("prs.*.json")]
    worker_outbox = [p for p in outbox_payloads if p["transcript_path"] == str(worker_transcript)]
    assert len(worker_outbox) == 1
    assert worker_outbox[0]["session_id"] == worker_conversation_id
    assert worker_outbox[0]["control_path"] == "unmanaged"
