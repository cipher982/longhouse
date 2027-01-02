"""The shipped Antigravity hook, run as Antigravity runs it: a script, an event and JSON on stdin."""

from __future__ import annotations

import json
import os
import socket
import subprocess
import tempfile
from pathlib import Path
from typing import Any

import pytest

from zerg.provider_contract.antigravity_hook_inbox import _ANTIGRAVITY_HOOK_SCRIPT
from zerg.qa.antigravity_hook_fixture import install_hook_resolver

SESSION = "11111111-1111-4111-8111-111111111111"
CONVERSATION = "22222222-2222-4222-8222-222222222222"


def _env(root: Path, session_id: str | None = SESSION) -> dict[str, str]:
    resolver = install_hook_resolver(root / "test-engine", session_id)
    return {
        **os.environ,
        "PATH": f"{resolver}{os.pathsep}{os.environ['PATH']}",
        "LONGHOUSE_HOME": str(root),
        "LONGHOUSE_MANAGED_PROVIDER": "antigravity",
        "LONGHOUSE_MANAGED_SESSION_ID": "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa",
    }


def _file(root: Path) -> Path:
    path = root / "conversation.json"
    path.write_text("{}", encoding="utf-8")
    return path


def _transcript(root: Path, conversation_id: str = CONVERSATION) -> Path:
    path = root / "brain" / conversation_id / ".system_generated" / "logs" / "transcript_full.jsonl"
    path.parent.mkdir(parents=True)
    path.write_text("{}\n", encoding="utf-8")
    return path


def _run(root: Path, event: str, transcript: Path, env: dict[str, str], conversation_id: str = CONVERSATION, **payload: Any):
    script = root / "hook.sh"
    script.write_text(_ANTIGRAVITY_HOOK_SCRIPT.replace("__LONGHOUSE_HOME__", str(root)), encoding="utf-8")
    script.chmod(0o755)
    payload = {"conversationId": conversation_id, "transcriptPath": str(transcript), "workspacePaths": [str(root)]} | payload
    stdin = json.dumps({key: value for key, value in payload.items() if value is not None})
    completed = subprocess.run([str(script), event], input=stdin, text=True, capture_output=True, env=env, check=False)
    assert completed.returncode == 0, completed.stderr
    return completed


def _presence(root: Path) -> list[dict[str, Any]]:
    return [json.loads(path.read_text()) for path in (root / "agent" / "outbox").glob("prs.*.json")]


def _states(root: Path) -> dict[str, dict[str, Any]]:
    sessions = root / "managed-local" / "antigravity" / "sessions"
    return {path.stem: json.loads(path.read_text()) for path in sessions.glob("*.json")}


def test_a_hook_that_cannot_run_lets_the_provider_go_on(tmp_path: Path) -> None:
    env = _env(tmp_path) | {"LONGHOUSE_HOOK_PYTHON": str(tmp_path / "missing-python")}
    completed = _run(tmp_path, "Stop", _file(tmp_path), env, fullyIdle=True)
    assert "continuing provider execution" in completed.stderr


def test_a_stop_with_background_tasks_still_running_ends_the_turn(tmp_path: Path) -> None:
    """agy's Stop says fullyIdle false while a background shell runs; the turn is still over."""
    _run(tmp_path, "Stop", _file(tmp_path), _env(tmp_path), fullyIdle=False)
    [presence] = _presence(tmp_path)
    assert presence["state"] == "idle"
    state = _states(tmp_path)[SESSION]
    assert (state["state"], state["last_hook_event"]) == ("idle", "Stop")


def test_the_engines_answer_names_the_session_not_the_environment(tmp_path: Path) -> None:
    env = _env(tmp_path)
    _run(tmp_path, "Stop", _file(tmp_path), env, fullyIdle=True)
    [presence] = _presence(tmp_path)
    assert presence["control_path"] == "managed"
    assert presence["session_id"] == SESSION != env["LONGHOUSE_MANAGED_SESSION_ID"]


@pytest.mark.parametrize("parent_provider", ["claude", "antigravity"])
def test_an_inherited_identity_the_engine_does_not_confirm_is_ignored(tmp_path: Path, parent_provider: str) -> None:
    env = _env(tmp_path, None) | {"LONGHOUSE_MANAGED_PROVIDER": parent_provider}
    _run(tmp_path, "Stop", _file(tmp_path), env, fullyIdle=True)
    assert _states(tmp_path)[CONVERSATION]["session_id"] == CONVERSATION
    [presence] = _presence(tmp_path)
    assert presence["control_path"] == "unmanaged"


def test_a_console_turn_writes_no_managed_state(tmp_path: Path) -> None:
    env = _env(tmp_path) | {"LONGHOUSE_ANTIGRAVITY_ACP_MODE": "1"}
    completed = _run(tmp_path, "PreInvocation", _transcript(tmp_path), env)
    assert json.loads(completed.stdout) == {"injectSteps": []}
    assert _presence(tmp_path) == []
    assert _states(tmp_path) == {}


def test_a_stop_that_names_the_summary_file_wakes_and_binds_the_full_transcript(tmp_path: Path) -> None:
    transcript = _transcript(tmp_path)
    mirror = transcript.with_name("transcript.jsonl")
    mirror_bytes = b"truncated summary with distinct tool argument bytes\n"
    mirror.write_bytes(mirror_bytes)
    # Unix socket paths have a short platform limit, which pytest's own path can pass.
    with tempfile.TemporaryDirectory(prefix="lh-agy-") as directory:
        home = Path(directory)
        (home / "agent").mkdir()
        with socket.socket(socket.AF_UNIX, socket.SOCK_STREAM) as listener:
            listener.bind(str(home / "agent" / "transcript-wake.sock"))
            listener.listen(1)
            listener.settimeout(2)
            env = _env(home) | {"LONGHOUSE_ANTIGRAVITY_STATE_DIR": str(home / "sessions")}
            # The home the hook was installed for is another one, and agy names no workspace.
            _run(tmp_path, "Stop", mirror, env, fullyIdle=True, workspacePaths=None)
            stream, _ = listener.accept()
            with stream:
                received = bytearray()
                while chunk := stream.recv(4096):
                    received.extend(chunk)
        wake = json.loads(received)
        assert wake["path"] == str(transcript)
        assert wake["file_len_hint"] == transcript.stat().st_size
        [presence] = _presence(home)
        assert presence["transcript_path"] == str(transcript)
        state = json.loads((home / "sessions" / f"{SESSION}.json").read_text())
        assert state["transcript_path"] == str(transcript)
    assert mirror.read_bytes() == mirror_bytes


def test_a_swarm_worker_does_not_take_over_the_session_it_inherits(tmp_path: Path) -> None:
    worker = "33333333-3333-4333-8333-333333333333"
    primary_transcript, worker_transcript = _transcript(tmp_path), _transcript(tmp_path, worker)
    inbox = tmp_path / "managed-local" / "antigravity" / "inbox" / SESSION
    inbox.mkdir(parents=True)
    inbox.chmod(0o700)
    message = inbox / "msg-0001.json"
    message.write_text(json.dumps({"id": "msg-1", "text": "coordinator only", "intent": "send"}), encoding="utf-8")
    message.chmod(0o600)
    env = _env(tmp_path)

    _run(tmp_path, "SessionStart", primary_transcript, env)
    completed = _run(tmp_path, "PreInvocation", worker_transcript, env, worker)

    assert json.loads(completed.stdout) == {"injectSteps": []}
    assert message.exists(), "the worker took the coordinator's message"
    states = _states(tmp_path)
    assert states[SESSION]["conversation_id"] == CONVERSATION
    assert states[SESSION]["transcript_path"] == str(primary_transcript)
    assert states[worker]["session_id"] == worker
    [presence] = [one for one in _presence(tmp_path) if one["transcript_path"] == str(worker_transcript)]
    assert (presence["session_id"], presence["control_path"]) == (worker, "unmanaged")
