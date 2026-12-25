from __future__ import annotations

import argparse
import hashlib
import json
import sqlite3
from pathlib import Path

import pytest

from zerg.qa import live_session_toolkit
from zerg.qa.live_session_toolkit import TranscriptShipper
from zerg.qa.live_session_toolkit import _accept_claude_permission_prompt
from zerg.qa.live_session_toolkit import _cursor_projection_diagnostics
from zerg.qa.live_session_toolkit import _write_best_effort_json
from zerg.qa.live_session_toolkit import isolated_provider_home
from zerg.qa.live_session_toolkit import write_json as write_codex_json


def _args(tmp_path: Path) -> argparse.Namespace:
    return argparse.Namespace(
        engine=tmp_path / "engine",
        longhouse_cli=tmp_path / "longhouse",
        repo_root=tmp_path / "repo",
        api_url="http://127.0.0.1:9",
        agents_token="device-token",
        provider_bin=tmp_path / "provider",
    )


def test_cursor_projection_diagnostics_capture_marker_and_binding_state(tmp_path: Path) -> None:
    home = tmp_path / "home"
    transcript = home / ".cursor" / "projects" / "workspace" / "agent-transcripts" / "conversation-1" / "conversation-1.jsonl"
    transcript.parent.mkdir(parents=True)
    transcript.write_bytes(b'{"text":"LH_CURSOR_POST_test"}\n')
    longhouse_home = home / ".longhouse"
    binding_dir = longhouse_home / "managed-local" / "cursor-helm" / "binding-probes"
    binding_dir.mkdir(parents=True)
    (binding_dir / "session-1.json").write_text(
        json.dumps(
            {
                "schema_version": 2,
                "provider": "cursor",
                "status": "observed",
                "session_id": "session-1",
                "conversation_uuid": "conversation-1",
                "run_id": "run-1",
            }
        ),
        encoding="utf-8",
    )

    payload = live_session_toolkit._cursor_projection_diagnostics(
        environment={
            "HOME": str(home),
            "CURSOR_HOME": str(home / ".cursor"),
            "LONGHOUSE_HOME": str(longhouse_home),
        },
        state={"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_POST_test",
        engine_db_path=tmp_path / "missing.db",
        phase="post-resume-before-flush",
    )

    assert payload["schema"] == "cursor_projection_diagnostics.v3"
    assert payload["managed_state"][0]["fields"]["conversation_uuid"] == "conversation-1"
    assert payload["engine_db"]["present"] is False
    assert len(payload["files"]) == 1
    assert payload["files"][0]["kind"] == "agent_transcript"
    assert payload["files"][0]["marker_observed"] is True
    assert payload["files"][0]["marker_count"] == 1


def test_cursor_projection_diagnostics_capture_source_epoch_lineage(tmp_path: Path) -> None:
    db_path = tmp_path / "shipper.db"
    connection = sqlite3.connect(db_path)
    try:
        connection.executescript(
            """
            CREATE TABLE source_epoch_registry (
                source_epoch TEXT PRIMARY KEY,
                provider TEXT NOT NULL,
                opaque_source_id TEXT NOT NULL,
                predecessor_epoch TEXT,
                start_reason TEXT NOT NULL,
                max_observed_len INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE source_epoch_lane_state (
                source_epoch TEXT NOT NULL,
                lane TEXT NOT NULL,
                last_position INTEGER NOT NULL,
                updated_at TEXT NOT NULL
            );
            CREATE TABLE pending_source_envelope (
                source_epoch TEXT PRIMARY KEY,
                source_path TEXT NOT NULL,
                range_start INTEGER NOT NULL,
                range_end INTEGER NOT NULL,
                envelope_id TEXT NOT NULL,
                raw_bytes INTEGER NOT NULL,
                event_count INTEGER NOT NULL,
                has_reply_evidence INTEGER NOT NULL,
                has_more INTEGER NOT NULL,
                created_at TEXT NOT NULL,
                attempt_count INTEGER NOT NULL,
                last_attempt_at TEXT,
                blocked_at TEXT,
                block_kind TEXT,
                block_detail TEXT
            );
            INSERT INTO source_epoch_registry VALUES
                ('new', 'cursor', 'path-sha256:abc', 'old', 'revision_change', 42, 'now', 'now');
            INSERT INTO source_epoch_lane_state VALUES ('old', 'durable', 42, 'now');
            INSERT INTO pending_source_envelope VALUES
                ('new', '/tmp/transcript.jsonl', 0, 42, 'env', 42, 1, 1, 0,
                 'now', 2, 'now', 'now', 'source_epoch_conflict_unresolved',
                 'predecessor_not_open_for_this_identity');
            """
        )
        connection.commit()
    finally:
        connection.close()

    payload = live_session_toolkit._cursor_projection_diagnostics(
        environment={"HOME": str(tmp_path / "home")},
        state={"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_POST_test",
        engine_db_path=db_path,
        phase="post-resume-after-flush",
    )

    engine_db = payload["engine_db"]
    assert engine_db["table_rows"]["source_epoch_registry"][0]["predecessor_epoch"] == "old"
    assert engine_db["table_rows"]["source_epoch_lane_state"][0]["last_position"] == 42
    pending = engine_db["table_rows"]["pending_source_envelope"][0]
    assert pending["block_kind"] == "source_epoch_conflict_unresolved"
    assert pending["block_detail"] == "predecessor_not_open_for_this_identity"


def test_cursor_projection_diagnostics_hashes_untrusted_block_detail(tmp_path: Path) -> None:
    db_path = tmp_path / "shipper.db"
    connection = sqlite3.connect(db_path)
    try:
        connection.execute("CREATE TABLE pending_source_envelope (source_epoch TEXT, block_kind TEXT, block_detail TEXT)")
        block_detail = "Authorization: Bearer sk-live-XXX " + ("x" * 2048)
        connection.execute(
            "INSERT INTO pending_source_envelope VALUES (?, ?, ?)",
            ("epoch", "source_epoch_conflict_unresolved", block_detail),
        )
        connection.commit()
    finally:
        connection.close()

    payload = live_session_toolkit._cursor_projection_diagnostics(
        environment={"HOME": str(tmp_path / "home")},
        state={"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_POST_test",
        engine_db_path=db_path,
        phase="post-resume-after-flush",
    )

    pending = payload["engine_db"]["table_rows"]["pending_source_envelope"][0]
    assert pending["block_detail"] == "<omitted>"
    assert pending["block_detail_length"] == len(block_detail)
    assert pending["block_detail_sha256"] == hashlib.sha256(block_detail.encode()).hexdigest()
    assert "Authorization" not in json.dumps(payload)


def test_cursor_projection_diagnostics_retains_active_wal_marker(tmp_path: Path) -> None:
    home = tmp_path / "home"
    store = home / ".cursor" / "projects" / "conversation-1" / "store.db"
    store.parent.mkdir(parents=True)

    connection = sqlite3.connect(store)
    try:
        connection.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)")
        connection.execute("CREATE TABLE blobs (id TEXT PRIMARY KEY, value BLOB)")
        connection.execute("INSERT INTO meta(key, value) VALUES ('0', 'conversation-1')")
        connection.commit()
    finally:
        connection.close()
    wal = store.with_name("store.db-wal")
    wal.write_bytes(b"uncheckpointed LH_CURSOR_SEED_wal-marker")

    payload = _cursor_projection_diagnostics(
        environment={
            "HOME": str(home),
            "CURSOR_HOME": str(home / ".cursor"),
            "LONGHOUSE_HOME": str(home / ".longhouse"),
        },
        state={"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_SEED_wal-marker",
        engine_db_path=tmp_path / "missing.db",
        phase="initial-seed-after-flush",
    )

    wal_observation = next(item for item in payload["files"] if item["kind"] == "store_db_wal")
    assert wal_observation["marker_observed"] is True


def test_cursor_projection_diagnostics_are_non_authoritative_on_capture_or_write_failure(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    evidence = tmp_path / "evidence"
    evidence.mkdir()
    shipper = object.__new__(TranscriptShipper)
    shipper.evidence_root = evidence
    shipper.engine_environment = {}
    shipper.db_path = tmp_path / "engine.db"
    monkeypatch.setattr(
        live_session_toolkit,
        "_cursor_projection_diagnostics",
        lambda **_kwargs: (_ for _ in ()).throw(OSError("read race")),
    )

    path = shipper.capture_cursor_projection_diagnostics(
        {"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_SEED_test",
        label="initial-seed-before-send",
    )

    payload = json.loads(Path(path).read_text())
    assert payload["schema"] == "cursor_projection_diagnostics_unavailable.v1"
    assert payload["status"] == "unavailable"

    monkeypatch.setattr(
        live_session_toolkit,
        "write_json",
        lambda *_args, **_kwargs: (_ for _ in ()).throw(OSError("disk full")),
    )
    assert shipper.capture_cursor_projection_diagnostics(
        {"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_SEED_test",
        label="initial-seed-after-flush",
    ).endswith("initial-seed-after-flush.json")
    assert _write_best_effort_json(evidence / "correlation.json", {"ok": True}) is False


_TRANSCRIPT_PATH = "/home/.cursor/projects/workspace/agent-transcripts/conversation-1/conversation-1.jsonl"


def _delivery_snapshot(
    *,
    transcript_bytes: int = 899,
    transcript_shipped: int = 899,
    marker_count: int = 2,
    store_root: str | None = "root-2",
    engine_root: str | None = "root-2",
    records_captured: int = 34,
    records_shipped: int = 34,
    pending: int = 0,
    session_id: str = "s1",
) -> dict[str, object]:
    """A projection snapshot: Cursor's two records of one conversation beside the engine's epochs for them.

    The store epoch counts records and the transcript epoch counts bytes, as
    the engine sets them; the defaults are a turn delivered in full.
    """

    transcript_epoch = "path-sha256:" + hashlib.sha256(_TRANSCRIPT_PATH.encode()).hexdigest()
    return {
        "schema": "cursor_projection_diagnostics.v3",
        "session_id": "s1",
        "provider_session_id": "conversation-1",
        "files": [
            {"kind": "agent_transcript", "path": _TRANSCRIPT_PATH, "size": transcript_bytes, "marker_count": marker_count},
            # Another conversation's store in the same home: never this turn's root.
            {
                "kind": "store_db",
                "path": "/home/.cursor/chats/y/store.db",
                "conversation_uuid": "conversation-0",
                "latest_root_blob_id": "root-9",
            },
            {
                "kind": "store_db",
                "path": "/home/.cursor/chats/x/store.db",
                "size": 61440,
                "conversation_uuid": "conversation-1",
                "latest_root_blob_id": store_root,
            },
        ],
        "engine_db": {
            "present": True,
            "table_rows": {
                "source_epoch_registry": [
                    {"source_epoch": "t-live", "opaque_source_id": transcript_epoch, "bound_session_id": session_id},
                    {
                        "source_epoch": "t-ended",
                        "opaque_source_id": transcript_epoch,
                        "bound_session_id": session_id,
                        "ended_at": "2026-01-01T00:00:00+00:00",
                    },
                    {
                        "source_epoch": "store",
                        "opaque_source_id": "cursor-store-v1:conversation-1",
                        "bound_session_id": session_id,
                        "max_observed_len": records_captured,
                    },
                    {"source_epoch": "other", "opaque_source_id": "path-sha256:feed", "bound_session_id": "another-session"},
                ],
                "source_epoch_lane_state": [
                    {"source_epoch": "t-live", "lane": "durable", "last_position": transcript_shipped},
                    {"source_epoch": "t-ended", "lane": "durable", "last_position": 400},
                    {"source_epoch": "store", "lane": "durable", "last_position": records_shipped},
                    {"source_epoch": "other", "lane": "durable", "last_position": 9000},
                ],
                "pending_source_envelope": [{"source_epoch": "store", "envelope_id": f"e{n}"} for n in range(pending)],
                "cursor_store_root_state": ([{"conversation_uuid": "conversation-1", "root_blob_id": engine_root}] if engine_root else []),
            },
        },
    }


def test_cursor_turn_delivery_is_counted_over_the_turn_whoever_shipped() -> None:
    delivery = live_session_toolkit.cursor_turn_delivery

    # The engine recorded the store's latest root, shipped every record it captured
    # and the whole of the transcript that holds prompt and reply.
    assert delivery(_delivery_snapshot()) == {
        "known": True,
        "source_holds_prompt_and_reply": True,
        "store_root_captured": True,
        "store_captured_records": 34,
        "store_shipped_records": 34,
        "projection_bytes": 899,
        "projection_shipped_bytes": 899,
        "pending_envelopes": 0,
        "delivered": True,
    }
    # The engine has not read the store as it stands: what the transcript is rendered from is not captured.
    behind_store = delivery(_delivery_snapshot(engine_root="root-1"))
    assert (behind_store["known"], behind_store["store_root_captured"], behind_store["delivered"]) == (True, False, False)
    assert delivery(_delivery_snapshot(engine_root=None))["delivered"] is False
    # Captured and not all shipped, in records; or an envelope still waiting.
    assert delivery(_delivery_snapshot(records_shipped=33))["delivered"] is False
    assert delivery(_delivery_snapshot(pending=1))["delivered"] is False
    # The raw transcript is behind, in bytes.
    assert delivery(_delivery_snapshot(transcript_shipped=757))["delivered"] is False
    # Cursor's transcript holds only the prompt: there is no reply to have shipped.
    no_reply = delivery(_delivery_snapshot(marker_count=1))
    assert (no_reply["source_holds_prompt_and_reply"], no_reply["delivered"]) == (False, False)
    # Another session's epochs are not this turn's delivery, however far they got.
    assert delivery(_delivery_snapshot(session_id="another-session"))["delivered"] is False


def test_cursor_turn_delivery_never_compares_records_with_bytes() -> None:
    """The store's epoch counts records and the transcript's counts bytes; each is held to its own kind."""

    delivery = live_session_toolkit.cursor_turn_delivery

    # A store position far past the transcript's size says nothing about the transcript.
    lagging_transcript = delivery(_delivery_snapshot(records_captured=5000, records_shipped=5000, transcript_shipped=180))
    assert lagging_transcript["delivered"] is False
    assert (lagging_transcript["store_shipped_records"], lagging_transcript["projection_shipped_bytes"]) == (5000, 180)
    # And a transcript shipped in full says nothing about records the store epoch has not shipped.
    lagging_store = delivery(_delivery_snapshot(records_captured=40, records_shipped=34))
    assert lagging_store["delivered"] is False
    # The root another conversation's store stands at is not this one's: the engine
    # having recorded "root-9" for this conversation would be a root this store never had.
    assert delivery(_delivery_snapshot(engine_root="root-9"))["store_root_captured"] is False

    # A snapshot that does not hold what the judgement needs says nothing either way:
    # one that could not be taken, and one from before the store's root was recorded.
    unavailable = delivery({"schema": "cursor_projection_diagnostics_unavailable.v1", "status": "unavailable"})
    assert (unavailable["known"], unavailable["delivered"]) == (False, False)
    older = _delivery_snapshot(store_root=None)
    del older["engine_db"]["table_rows"]["cursor_store_root_state"]
    assert (delivery(older)["known"], delivery(older)["delivered"]) == (False, False)
    assert delivery(_delivery_snapshot(store_root=None))["known"] is False


def test_the_projection_snapshot_records_the_roots_delivery_is_judged_by(tmp_path: Path) -> None:
    """Cursor's latest root from its own store, and the root the engine has recorded: ids, never content."""

    home = tmp_path / "home"
    store = home / ".cursor" / "chats" / "workspace" / "conversation-1" / "store.db"
    store.parent.mkdir(parents=True)
    metadata = json.dumps({"agentId": "conversation-1", "latestRootBlobId": "root-2"}).encode().hex()
    with sqlite3.connect(store) as connection:
        connection.execute("CREATE TABLE meta (key TEXT PRIMARY KEY, value TEXT)")
        connection.execute("CREATE TABLE blobs (id TEXT PRIMARY KEY, data BLOB)")
        connection.execute("INSERT INTO meta VALUES ('0', ?)", (metadata,))
    engine_db = tmp_path / "engine.db"
    with sqlite3.connect(engine_db) as connection:
        connection.execute(
            "CREATE TABLE cursor_store_root_state "
            "(conversation_uuid TEXT PRIMARY KEY, root_blob_id TEXT, message_blob_ids_json TEXT, updated_at TEXT)"
        )
        connection.execute(
            "INSERT INTO cursor_store_root_state VALUES ('conversation-1', 'root-2', '[\"secret-id\"]', '2026-01-01T00:00:00+00:00')"
        )

    payload = live_session_toolkit._cursor_projection_diagnostics(
        environment={"HOME": str(home), "CURSOR_HOME": str(home / ".cursor"), "LONGHOUSE_HOME": str(home / ".longhouse")},
        state={"session_id": "session-1", "provider_session_id": "conversation-1"},
        marker="LH_CURSOR_POST_test",
        engine_db_path=engine_db,
        phase="resume-bootstrap-at-timeout",
    )

    assert payload["schema"] == "cursor_projection_diagnostics.v3"
    (observed,) = [item for item in payload["files"] if item["kind"] == "store_db"]
    assert (observed["conversation_uuid"], observed["latest_root_blob_id"]) == ("conversation-1", "root-2")
    assert payload["engine_db"]["table_rows"]["cursor_store_root_state"] == [
        {"conversation_uuid": "conversation-1", "root_blob_id": "root-2", "updated_at": "2026-01-01T00:00:00+00:00"}
    ]
    # A value that is not the hex JSON Cursor writes yields no root, not an error.
    unread = {"conversation_uuid": None, "latest_root_blob_id": None}
    assert live_session_toolkit._cursor_store_root("not hex") == unread
    assert live_session_toolkit._cursor_store_root(None) == unread
    assert live_session_toolkit._cursor_store_root(metadata.encode())["latest_root_blob_id"] == "root-2"


def test_codex_resume_receipts_normalize_path_values(tmp_path: Path) -> None:
    receipt = tmp_path / "receipt.json"
    write_codex_json(receipt, {"path": tmp_path / "provider"})

    assert json.loads(receipt.read_text()) == {"path": str(tmp_path / "provider")}


def test_native_resume_rejects_normal_provider_home(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("HOME", "/root")
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_SANDBOX", "provider-qualification-bwrap-v3")
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_HOME", "/root")

    with pytest.raises(RuntimeError, match="isolated provider HOME"):
        isolated_provider_home()


def test_native_resume_requires_the_factory_sandbox_marker(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    home = tmp_path / "provider-home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.delenv("LONGHOUSE_QUALIFICATION_SANDBOX", raising=False)
    monkeypatch.delenv("LONGHOUSE_QUALIFICATION_HOME", raising=False)

    with pytest.raises(RuntimeError, match="qualification sandbox"):
        isolated_provider_home()


def test_native_resume_accepts_disposable_provider_home(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    home = tmp_path / "provider-home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_SANDBOX", "provider-qualification-bwrap-v3")
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_HOME", str(home))

    assert isolated_provider_home() == home


def test_native_resume_accepts_the_prove_scratch_home_and_no_other_marker(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    # `make prove` names its own isolation (a fresh HOME in the run's scratch on a disposable host), never the factory's.
    home = tmp_path / "provider-home"
    home.mkdir()
    monkeypatch.setenv("HOME", str(home))
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_HOME", str(home))
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_SANDBOX", "longhouse-prove-scratch-v1")
    assert isolated_provider_home() == home
    monkeypatch.setenv("LONGHOUSE_QUALIFICATION_SANDBOX", "anything-else")
    with pytest.raises(RuntimeError, match="qualification sandbox"):
        isolated_provider_home()


def test_claude_permission_prompt_is_acknowledged_once(tmp_path: Path) -> None:
    recording = tmp_path / "claude.tty"
    recording.write_text("1. No, exit\n2. Yes, I accept\n", encoding="utf-8")

    class FakeProcess:
        claude_permission_acceptance_sent = False

        def __init__(self) -> None:
            self.recording = recording
            self.sent: list[str] = []

        def send(self, value: str) -> None:
            self.sent.append(value)

    process = FakeProcess()

    _accept_claude_permission_prompt(process)  # type: ignore[arg-type]
    _accept_claude_permission_prompt(process)  # type: ignore[arg-type]

    assert process.sent == ["2\r"]
    assert process.claude_permission_acceptance_sent is True


def test_latest_claude_startup_prompt_uses_append_only_order() -> None:
    permission = "No,exitYes,Iaccept"
    trust = "No,exitYes,Itrustthisfolder"
    channel = "Iamusingthisforlocaldevelopment"
    theme = "Choosethetextstyle"
    api_key = "DetectedacustomAPIkey"
    security_notes = "Securitynotes"

    assert live_session_toolkit.latest_claude_startup_prompt(f"{trust}{permission}") == "permission"
    assert live_session_toolkit.latest_claude_startup_prompt(f"{permission}{trust}") == "trust"
    assert live_session_toolkit.latest_claude_startup_prompt(f"{trust}{channel}") == "channel"
    assert live_session_toolkit.latest_claude_startup_prompt(f"{permission}{theme}") == "theme"
    assert live_session_toolkit.latest_claude_startup_prompt(f"{theme}{api_key}") == "api_key"
    assert live_session_toolkit.latest_claude_startup_prompt(f"{api_key}{security_notes}") == "security_notes"
    assert live_session_toolkit.latest_claude_startup_prompt("ClaudeCode") is None


def test_unnumbered_claude_permission_prompt_waits_across_both_repaints(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    recording = tmp_path / "claude.tty"
    recording.write_text("No, exit\nYes, I accept\n", encoding="utf-8")

    class FakeProcess:
        claude_permission_acceptance_sent = False

        def __init__(self) -> None:
            self.recording = recording
            self.sent: list[str] = []

        def send(self, value: str) -> None:
            self.sent.append(value)

    ticks = iter((0.0, 0.5, 1.0, 1.5, 2.0))
    monkeypatch.setattr(live_session_toolkit.time, "monotonic", lambda: next(ticks))
    process = FakeProcess()

    for _ in range(5):
        _accept_claude_permission_prompt(process)  # type: ignore[arg-type]

    assert process.sent == ["\x1b[B", "\r"]
    assert process.claude_permission_acceptance_sent is True


def test_provider_state_evidence_redacts_nested_secrets() -> None:
    from zerg.qa.live_session_toolkit import redact_state_for_evidence

    state = redact_state_for_evidence(
        {
            "session_id": "session-1",
            "auth_token": "bridge-secret",
            "nested": {"hook_token": "hook-secret", "provider_pid": 123},
        }
    )

    assert state == {
        "session_id": "session-1",
        "auth_token": "<redacted>",
        "nested": {"hook_token": "<redacted>", "provider_pid": 123},
    }
