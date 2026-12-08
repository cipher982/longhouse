"""The fake cursor-agent (zerg/qa/fake_cursor/cursor-agent) against the real scripted model server.

Each test runs the fake in a scratch HOME and checks that what it writes and does has Cursor's shapes: the print-mode
stream, the store and its root, the projection, the hooks, and the TUI's queue-then-steer.
"""

from __future__ import annotations

import contextlib
import hashlib
import json
import os
import re
import select
import sqlite3
import subprocess
import sys
import threading
import time
from collections.abc import Iterator
from pathlib import Path

import pytest

from zerg.services.cursor_transcript import decode_store_db

SERVER_ROOT = Path(__file__).resolve().parents[1]
FAKE = SERVER_ROOT / "zerg" / "qa" / "fake_cursor" / "cursor-agent"


@contextlib.contextmanager
def scripted_model(tmp_path: Path, turns: list[dict]) -> Iterator[tuple[str, Path]]:
    script = tmp_path / "script.json"
    script.write_text(json.dumps({"turns": turns}))
    port_file, receipt = tmp_path / "model.port", tmp_path / "receipt.json"
    process = subprocess.Popen(
        [sys.executable, "-m", "zerg.qa.scripted_model_server", "--port-file", str(port_file), "--script", str(script),
         "--receipt-file", str(receipt), "--dump-requests", str(tmp_path / "requests")],
        cwd=SERVER_ROOT, env={**os.environ, "PYTHONPATH": str(SERVER_ROOT)}, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL,
    )  # fmt: skip
    try:
        deadline = time.monotonic() + 10
        while not port_file.exists() and time.monotonic() < deadline:
            time.sleep(0.02)
        assert port_file.exists(), "scripted model did not start"
        yield f"http://127.0.0.1:{port_file.read_text().strip()}", receipt
    finally:
        process.terminate()
        process.wait(timeout=10)


def served(receipt: Path, turn_id: str) -> int:
    with contextlib.suppress(OSError, ValueError):
        rows = json.loads(receipt.read_text())["requests"]
        return sum(1 for r in rows if r["status"] == "served" and r["matched_turn_id"] == turn_id)
    return 0


def environment(tmp_path: Path, endpoint: str) -> dict[str, str]:
    home = tmp_path / "home"
    home.mkdir(exist_ok=True)
    return {"PATH": os.environ["PATH"], "HOME": str(home), "LANG": "C.UTF-8", "LONGHOUSE_SCRIPTED_MODEL_BASE_URL": endpoint}


def workspace(tmp_path: Path) -> Path:
    path = tmp_path / "ws"
    path.mkdir(exist_ok=True)
    return path.resolve()


def create_chat(env: dict[str, str], cwd: Path) -> str:
    done = subprocess.run([str(FAKE), "create-chat"], cwd=cwd, env=env, capture_output=True, text=True, timeout=30, check=True)
    return done.stdout.strip()


def store_dir(env: dict[str, str], cwd: Path, conversation: str) -> Path:
    return Path(env["HOME"]) / ".cursor" / "chats" / hashlib.md5(str(cwd).encode()).hexdigest() / conversation  # noqa: S324


def store_messages(db: Path) -> tuple[dict, list[dict]]:
    """meta['0'] and the root's messages in order, read the way the engine reads them (cursor_store.rs)."""

    with contextlib.closing(sqlite3.connect(f"file:{db}?mode=ro", uri=True)) as conn:
        meta = json.loads(bytes.fromhex(conn.execute("SELECT value FROM meta WHERE key = '0'").fetchone()[0]))
        root = bytes(conn.execute("SELECT data FROM blobs WHERE id = ?", (meta["latestRootBlobId"],)).fetchone()[0])
        assert hashlib.sha256(root).hexdigest() == meta["latestRootBlobId"]
        ids, index = [], 0
        while index < len(root):
            key, index = root[index], index + 1  # every field here has a one-byte key
            wire = key & 7
            if wire == 0:
                while root[index] & 0x80:
                    index += 1
                index += 1
            else:
                length, index = root[index], index + 1
                if key >> 3 == 1:
                    ids.append(root[index : index + length].hex())
                index += length
        messages = []
        for blob_id in ids:
            data = bytes(conn.execute("SELECT data FROM blobs WHERE id = ?", (blob_id,)).fetchone()[0])
            assert hashlib.sha256(data).hexdigest() == blob_id
            messages.append(json.loads(data))
    return meta, messages


def projection(env: dict[str, str], cwd: Path, conversation: str) -> list[dict]:
    slug = re.sub(r"[^A-Za-z0-9]", "-", str(cwd)).lstrip("-")
    path = Path(env["HOME"]) / ".cursor" / "projects" / slug / "agent-transcripts" / conversation / f"{conversation}.jsonl"
    return [json.loads(line) for line in path.read_text().splitlines()]


def run_print(env: dict[str, str], cwd: Path, conversation: str, prompt: str, *extra: str) -> tuple[int, list[dict]]:
    done = subprocess.run(
        [str(FAKE), "--print", "--output-format", "stream-json", "--workspace", str(cwd), "--resume", conversation, *extra,
         "--trust", "--force", "--approve-mcps", "--", prompt],
        cwd=cwd, env=env, capture_output=True, text=True, timeout=60, check=False,
    )  # fmt: skip
    return done.returncode, [json.loads(line) for line in done.stdout.splitlines() if line.strip()]


def test_create_chat_leaves_an_empty_store_and_sidecar(tmp_path: Path) -> None:
    env, cwd = environment(tmp_path, "http://127.0.0.1:9"), workspace(tmp_path)
    conversation = create_chat(env, cwd)
    meta, messages = store_messages(store_dir(env, cwd, conversation) / "store.db")
    assert meta["agentId"] == conversation and meta["name"] == "New Agent" and messages == []
    sidecar = json.loads((store_dir(env, cwd, conversation) / "meta.json").read_text())
    assert sidecar["cwd"] == str(cwd) and sidecar["schemaVersion"] == 1 and sidecar["createdAtMs"] == meta["createdAt"]


def test_print_turn_streams_cursor_events_and_writes_the_store(tmp_path: Path) -> None:
    turns = [
        {"id": "after", "match": "TOOLDONE7", "match_scope": "any_input", "reply": "all done"},
        {
            "id": "first",
            "match": "MARK7",
            "match_scope": "latest",
            "reply": "looking",
            "tool_call": {"type": "shell", "command": "echo TOOL''DONE7"},
        },
    ]
    with scripted_model(tmp_path, turns) as (endpoint, receipt):
        env, cwd = environment(tmp_path, endpoint), workspace(tmp_path)
        conversation = create_chat(env, cwd)
        code, events = run_print(env, cwd, conversation, "MARK7 please look")
        assert served(receipt, "first") == 1 and served(receipt, "after") == 1
    assert code == 0
    kinds = [(e["type"], e.get("subtype")) for e in events]
    assert kinds == [
        ("system", "init"),
        ("user", None),
        ("assistant", None),
        ("tool_call", "started"),
        ("tool_call", "completed"),
        ("assistant", None),
        ("result", "success"),
    ]
    assert {e["session_id"] for e in events} == {conversation}
    assert [e["message"]["content"][0]["text"] for e in events if e["type"] == "assistant"] == ["looking", "all done"]
    assert "TOOLDONE7" in events[4]["tool_call"]["shellToolCall"]["result"]["success"]["stdout"]
    assert events[-1]["result"] == "lookingall done" and events[-1]["is_error"] is False

    meta, messages = store_messages(store_dir(env, cwd, conversation) / "store.db")
    assert [m["role"] for m in messages] == ["system", "user", "user", "assistant", "tool", "assistant"]
    assert isinstance(messages[1]["content"], str) and messages[1]["content"].startswith("<user_info>")
    query = messages[2]["content"][0]["text"]
    assert query.startswith("<timestamp>") and query.endswith("<user_query>\nMARK7 please look\n</user_query>")
    assert [b["type"] for b in messages[3]["content"]] == ["text", "tool-call"]
    call = messages[3]["content"][1]
    assert call["toolName"] == "Shell" and messages[4]["id"] == call["toolCallId"]
    assert "TOOLDONE7" in messages[4]["content"][0]["result"]
    # The product's own decoder reads it: the prompt as a user row and the workspace from the root.
    decoded = decode_store_db(store_dir(env, cwd, conversation) / "store.db")
    assert decoded.session is not None and decoded.session.cwd == str(cwd)
    assert any(e.role == "user" and e.content_text == "MARK7 please look" for e in decoded.session.events)

    rows = projection(env, cwd, conversation)
    assert rows[0]["role"] == "user" and rows[-1] == {"type": "turn_ended", "status": "success"}
    assert {"type": "tool_use", "name": "Shell", "input": {"command": "echo TOOL''DONE7"}} in rows[1]["message"]["content"]
    assert not (store_dir(env, cwd, conversation) / "prompt_history.json").exists()  # print mode records no typed history


def test_partial_output_streams_deltas_then_flushes(tmp_path: Path) -> None:
    turns = [{"id": "t", "match": "MARK8", "match_scope": "latest", "reply": "one two three four"}]
    with scripted_model(tmp_path, turns) as (endpoint, _receipt):
        env, cwd = environment(tmp_path, endpoint), workspace(tmp_path)
        code, events = run_print(env, cwd, create_chat(env, cwd), "MARK8", "--stream-partial-output")
    assert code == 0
    assistant = [e for e in events if e["type"] == "assistant"]
    deltas = [e for e in assistant if "timestamp_ms" in e and "model_call_id" not in e]
    assert len(deltas) > 1 and "".join(e["message"]["content"][0]["text"] for e in deltas) == "one two three four"
    assert "timestamp_ms" not in assistant[-1] and assistant[-1]["message"]["content"][0]["text"] == "one two three four"


def test_a_failed_model_request_ends_the_turn_as_cursor_reports_one(tmp_path: Path) -> None:
    turns = [{"id": "bad", "match": "MARK9", "match_scope": "latest", "tool_call": {"name": "NoSuchTool", "arguments": {}}}]
    with scripted_model(tmp_path, turns) as (endpoint, _receipt):
        env, cwd = environment(tmp_path, endpoint), workspace(tmp_path)
        conversation = create_chat(env, cwd)
        code, events = run_print(env, cwd, conversation, "MARK9")
    assert code == 1
    assert events[-1]["type"] == "result" and events[-1]["is_error"] is True and "NoSuchTool" in events[-1]["result"]
    ended = projection(env, cwd, conversation)[-1]
    assert ended["type"] == "turn_ended" and ended["status"] == "error" and "NoSuchTool" in ended["error"]


class Terminal:
    """The fake's TUI on a pseudo-terminal, with its output drained on a thread."""

    def __init__(self, argv: list[str], cwd: Path, env: dict[str, str]) -> None:
        master, slave = os.openpty()
        self.master = master
        self.process = subprocess.Popen(argv, cwd=cwd, env=env, stdin=slave, stdout=slave, stderr=slave, start_new_session=True)
        os.close(slave)
        self.screen = b""
        self._reader = threading.Thread(target=self._drain, daemon=True)
        self._reader.start()

    def _drain(self) -> None:
        while True:
            ready, _, _ = select.select([self.master], [], [], 0.2)
            if self.process.poll() is not None and not ready:
                return
            if ready:
                try:
                    chunk = os.read(self.master, 4096)
                except OSError:
                    return
                if not chunk:
                    return
                self.screen += chunk

    def type(self, text: str) -> None:
        os.write(self.master, text.encode())

    def wait_for(self, predicate, seconds: float = 30.0) -> bool:
        deadline = time.monotonic() + seconds
        while time.monotonic() < deadline:
            if predicate():
                return True
            time.sleep(0.1)
        return predicate()

    def close(self) -> None:
        with contextlib.suppress(ProcessLookupError):
            self.process.kill()
        self.process.wait(timeout=10)
        with contextlib.suppress(OSError):
            os.close(self.master)


def hook_rows(log: Path) -> list[dict]:
    return [json.loads(line) for line in log.read_text().splitlines() if line.strip()] if log.exists() else []


def steer_turns(nonce: str) -> list[dict]:
    """The steer scenario's script, as terminal_truth_steer.plan_steer_cell writes it."""

    return [
        {"id": "settled", "match": f"TTSTEEROK{nonce}", "match_scope": "any_text", "reply": "noted"},
        {"id": "steered", "match": f"TTSTEER{nonce}", "match_scope": "any_text", "reply": f"TTSTEEROK{nonce} steered"},
        {"id": "closed", "match": f"TTSLEPT{nonce}", "match_scope": "any_input", "reply": "closed"},
        {
            "id": "first",
            "match": f"TTRUTH{nonce}",
            "match_scope": "latest",
            "tool_call": {"type": "shell", "command": f"sleep 3; printf '%s%s\\n' TTSLEP T{nonce}"},
        },
    ]


@pytest.fixture
def hooked(tmp_path: Path) -> tuple[Path, Path]:
    """A workspace whose .cursor/hooks.json logs every lifecycle payload."""

    cwd, log = workspace(tmp_path), tmp_path / "hooks.ndjson"
    command = f"cat >> {log}; echo >> {log}; echo '{{}}'"
    events = [
        "beforeSubmitPrompt",
        "preToolUse",
        "beforeShellExecution",
        "afterShellExecution",
        "postToolUse",
        "afterAgentResponse",
        "stop",
    ]
    (cwd / ".cursor").mkdir()
    (cwd / ".cursor" / "hooks.json").write_text(json.dumps({"version": 1, "hooks": {e: [{"command": command}] for e in events}}))
    return cwd, log


def test_tui_steer_takes_over_the_running_generation_at_its_tool_boundary(tmp_path: Path, hooked: tuple[Path, Path]) -> None:
    cwd, log = hooked
    with scripted_model(tmp_path, steer_turns("a1")) as (endpoint, receipt):
        env = environment(tmp_path, endpoint)
        conversation = create_chat(env, cwd)
        tui = Terminal([str(FAKE), "--resume", conversation, "--force"], cwd, env)
        try:
            assert tui.wait_for(lambda: b"Fake Cursor ready" in tui.screen)
            tui.type("TTRUTHa1 run the sleeping command\r")
            assert tui.wait_for(lambda: any(r["hook_event_name"] == "beforeShellExecution" for r in hook_rows(log)))
            tui.type("TTSTEERa1 also say steered\r")  # queued
            time.sleep(0.5)
            tui.type("\r")  # Enter on the empty prompt: inject the queue into this generation
            assert tui.wait_for(lambda: any(r["hook_event_name"] == "stop" for r in hook_rows(log)))
            assert served(receipt, "steered") == 1 and served(receipt, "closed") == 0
            tui.type("/exit\r")
            assert tui.wait_for(lambda: tui.process.poll() is not None, 10)
        finally:
            tui.close()
    rows = hook_rows(log)
    prompts = [r for r in rows if r["hook_event_name"] == "beforeSubmitPrompt"]
    assert [r["prompt"] for r in prompts] == ["TTRUTHa1 run the sleeping command", "TTSTEERa1 also say steered"]
    # As real Cursor: the queued line gets its own generation, announced when it is queued (mid-tool), and once injected
    # the rest of the turn reports that generation; the interrupted one never stops.
    first, steer = prompts[0]["generation_id"], prompts[1]["generation_id"]
    assert first != steer
    assert rows.index(prompts[1]) < next(i for i, r in enumerate(rows) if r["hook_event_name"] == "postToolUse")
    assert {r["generation_id"] for r in rows if r["hook_event_name"] in ("preToolUse", "postToolUse")} == {first}
    assert [(r["generation_id"], r["text"]) for r in rows if r["hook_event_name"] == "afterAgentResponse"] == [
        (steer, "TTSTEEROKa1 steered")
    ]
    assert [(r["generation_id"], r["status"]) for r in rows if r["hook_event_name"] == "stop"] == [(steer, "completed")]

    _meta, messages = store_messages(store_dir(env, cwd, conversation) / "store.db")
    assert [m["role"] for m in messages] == ["system", "user", "user", "assistant", "tool", "user", "assistant"]
    assert "TTSTEERa1 also say steered" in messages[5]["content"][0]["text"]
    history = json.loads((store_dir(env, cwd, conversation) / "prompt_history.json").read_text())
    assert "TTSTEERa1 also say steered" in history


def test_tui_queued_message_waits_for_the_turn_and_starts_the_next(tmp_path: Path, hooked: tuple[Path, Path]) -> None:
    cwd, log = hooked
    with scripted_model(tmp_path, steer_turns("b2")) as (endpoint, receipt):
        env = environment(tmp_path, endpoint)
        tui = Terminal([str(FAKE), "--resume", create_chat(env, cwd), "--force"], cwd, env)
        try:
            assert tui.wait_for(lambda: b"Fake Cursor ready" in tui.screen)
            tui.type("TTRUTHb2 run the sleeping command\r")
            assert tui.wait_for(lambda: any(r["hook_event_name"] == "beforeShellExecution" for r in hook_rows(log)))
            tui.type("TTSTEERb2 also say steered\r")  # one Enter only: a follow-up, not a steer
            assert tui.wait_for(lambda: sum(r["hook_event_name"] == "stop" for r in hook_rows(log)) == 2)
            assert served(receipt, "closed") == 1 and served(receipt, "steered") == 1
        finally:
            tui.close()
    rows = hook_rows(log)
    prompts = [r["generation_id"] for r in rows if r["hook_event_name"] == "beforeSubmitPrompt"]
    assert len(prompts) == 2 and prompts[0] != prompts[1]
    assert [r["generation_id"] for r in rows if r["hook_event_name"] == "stop"] == prompts


def test_tui_rename_and_idle_escape(tmp_path: Path) -> None:
    with scripted_model(tmp_path, [{"id": "w", "match": "WARM3", "match_scope": "latest", "reply": "ok"}]) as (endpoint, receipt):
        env, cwd = environment(tmp_path, endpoint), workspace(tmp_path)
        conversation = create_chat(env, cwd)
        tui = Terminal([str(FAKE), "--resume", conversation], cwd, env)
        try:
            assert tui.wait_for(lambda: b"Fake Cursor ready" in tui.screen)
            tui.type("WARM3 hi\x1b\r")  # the launcher's idle send: text, ESC (closes a popup), Enter
            assert tui.wait_for(lambda: served(receipt, "w") == 1)
            tui.type("/rename Proof Name\r")
            assert tui.wait_for(lambda: b"Chat renamed to Proof Name" in tui.screen)
        finally:
            tui.close()
    assert json.loads((store_dir(env, cwd, conversation) / "meta.json").read_text())["title"] == "Proof Name"
    meta, _messages = store_messages(store_dir(env, cwd, conversation) / "store.db")
    assert meta["name"] == "Proof Name"
