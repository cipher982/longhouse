from __future__ import annotations

from datetime import datetime
from datetime import timedelta
from datetime import timezone
from uuid import uuid4

import pytest
from sqlalchemy.orm import sessionmaker

from zerg.database import Base
from zerg.database import initialize_live_database
from zerg.database import make_engine
from zerg.models.agents import AgentSession
from zerg.models.agents import SessionLivePreview
from zerg.models.live_store import LiveRuntimeState
from zerg.services.session_live_previews import load_session_live_preview_map
from zerg.services.session_live_previews import supersede_session_live_preview
from zerg.services.session_runtime import RuntimeEventIngest
from zerg.services.session_runtime import ingest_runtime_events


def _make_sessionmaker(tmp_path, name: str):
    engine = make_engine(f"sqlite:///{tmp_path / name}")
    initialize_live_database(engine)
    engine = engine.execution_options(schema_translate_map={"agents": None})
    Base.metadata.create_all(bind=engine)
    return sessionmaker(bind=engine)


def _seed_session(db, *, started_at: datetime, provider: str = "codex") -> AgentSession:
    session = AgentSession(
        provider=provider,
        environment="test",
        project="live-preview-projection",
        device_id="cinder",
        cwd="/tmp/project",
        started_at=started_at,
        last_activity_at=started_at,
    )
    db.add(session)
    db.commit()
    db.refresh(session)
    return session


def _bridge_event(
    *,
    session_id,
    occurred_at: datetime,
    seq: int,
    live_text: str,
    item_id: str | None = None,
    item_seq: int | None = None,
    thread_id: str = "thread-1",
    turn_id: str = "turn-1",
    turn_completed: bool = False,
) -> RuntimeEventIngest:
    payload = {
        "progress_kind": "bridge_live_transcript_delta",
        "thread_id": thread_id,
        "turn_id": turn_id,
        "seq": seq,
        "live_text": live_text,
        "turn_completed": turn_completed,
    }
    if item_id is not None:
        payload["item_id"] = item_id
    if item_seq is not None:
        payload["item_seq"] = item_seq
    return RuntimeEventIngest(
        runtime_key=f"codex:{session_id}",
        session_id=session_id,
        provider="codex",
        device_id="cinder",
        source="codex_bridge_live",
        kind="progress_signal",
        occurred_at=occurred_at,
        dedupe_key=f"bridge:live:{session_id}:{thread_id}:{turn_id}:{item_id or 'legacy'}:{seq}:{live_text}",
        payload=payload,
    )


def _phase_event(*, session_id, occurred_at: datetime, run_id: str, phase: str = "running") -> RuntimeEventIngest:
    return RuntimeEventIngest(
        runtime_key=f"codex:{session_id}",
        session_id=session_id,
        run_id=run_id,
        provider="codex",
        device_id="cinder",
        source="codex_bridge",
        kind="phase_signal",
        phase=phase,
        occurred_at=occurred_at,
        dedupe_key=f"phase:{session_id}:{run_id}:{occurred_at.isoformat()}:{phase}",
        payload={},
    )


def _pi_event(
    *,
    session_id,
    occurred_at: datetime,
    seq: int,
    item_id: str,
    raw_event: dict,
    live_text: str | None = None,
    dedupe_key: str | None = None,
) -> RuntimeEventIngest:
    payload = {
        "progress_kind": "pi_print_stream",
        "thread_id": "pi-thread-1",
        "turn_id": "pi-turn-1",
        "item_id": item_id,
        "seq": seq,
        "event": raw_event,
    }
    if live_text is not None:
        payload["live_text"] = live_text
    return RuntimeEventIngest(
        runtime_key=f"pi:{session_id}",
        session_id=session_id,
        provider="pi",
        device_id="cinder",
        source="pi_print",
        kind="progress_signal",
        occurred_at=occurred_at,
        dedupe_key=dedupe_key or f"pi:stream:{session_id}:{seq}:{item_id}",
        payload=payload,
    )


def _omp_event(
    *,
    session_id,
    occurred_at: datetime,
    seq: int,
    raw_event: dict,
    live_text: str | None = None,
    assistant_message_index: int = 1,
    dedupe_key: str | None = None,
) -> RuntimeEventIngest:
    payload = {
        "progress_kind": "omp_print_stream",
        "thread_id": "omp-thread-1",
        "turn_id": "omp-turn-1",
        "seq": seq,
        "assistant_message_index": assistant_message_index,
        "event": raw_event,
    }
    if live_text is not None:
        payload["live_text"] = live_text
    return RuntimeEventIngest(
        runtime_key=f"omp:{session_id}",
        session_id=session_id,
        provider="omp",
        device_id="cinder",
        source="omp_print",
        kind="progress_signal",
        occurred_at=occurred_at,
        dedupe_key=dedupe_key or f"omp:stream:{session_id}:{seq}",
        payload=payload,
    )


def _omp_helm_event(
    *,
    session_id,
    occurred_at: datetime,
    seq: int,
    live_text: str,
    turn_id: str = "omp-turn-1",
    turn_completed: bool = False,
) -> RuntimeEventIngest:
    run_id = "00000000-0000-0000-0000-000000000001"
    return RuntimeEventIngest(
        runtime_key=f"omp:{session_id}",
        session_id=session_id,
        run_id=run_id,
        provider="omp",
        device_id="cinder",
        source="omp_helm_channel",
        kind="progress_signal",
        occurred_at=occurred_at,
        dedupe_key=f"omp-helm:stream:{session_id}:{turn_id}:{seq}",
        payload={
            "progress_kind": "omp_helm_stream",
            "run_id": run_id,
            "turn_id": turn_id,
            "seq": seq,
            "live_text": live_text,
            "turn_completed": turn_completed,
        },
    )


def test_omp_helm_stream_projects_live_text_across_turns(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "omp_helm_stream.db")
    now = datetime(2026, 9, 10, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="omp")
        partial = _omp_helm_event(
            session_id=session.id,
            occurred_at=now,
            seq=1,
            live_text="partial answer",
        )
        settled = _omp_helm_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=10),
            seq=2,
            live_text="final answer",
            turn_completed=True,
        )
        next_turn = _omp_helm_event(
            session_id=session.id,
            occurred_at=now + timedelta(seconds=1),
            seq=1,
            live_text="next answer",
            turn_id="omp-turn-2",
            turn_completed=True,
        )

        assert ingest_runtime_events(db, [partial, settled, next_turn]).accepted == 3
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "omp_helm_channel"
    assert row.turn_key == f"omp_helm_channel:{session.id}:unknown-thread:omp-turn-2"
    assert preview.text == "next answer"
    assert preview.provisional_complete is True


def test_omp_helm_stream_projects_live_text_and_completion(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "omp_helm_stream.db")
    now = datetime(2026, 9, 10, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="omp")
        partial = _omp_helm_event(
            session_id=session.id,
            occurred_at=now,
            seq=1,
            live_text="partial answer",
        )
        settled = _omp_helm_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=10),
            seq=2,
            live_text="final answer",
            turn_completed=True,
        )

        assert ingest_runtime_events(db, [partial, settled]).accepted == 2
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "omp_helm_channel"
    assert row.turn_key == f"omp_helm_channel:{session.id}:unknown-thread:omp-turn-1"
    assert preview.text == "final answer"
    assert preview.provisional_complete is True


def test_pi_helm_stream_projects_live_text_and_completion(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "pi_helm_stream.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def event(session_id, offset_ms, seq, text, completed=False):
        return RuntimeEventIngest(
            runtime_key=f"pi:{session_id}",
            session_id=session_id,
            run_id="00000000-0000-0000-0000-000000000001",
            provider="pi",
            device_id="cinder",
            source="pi_helm_channel",
            kind="progress_signal",
            occurred_at=now + timedelta(milliseconds=offset_ms),
            dedupe_key=f"pi-helm:stream:{session_id}:t1:{seq}",
            payload={
                "progress_kind": "pi_helm_stream",
                "turn_id": "run:1:1",
                "seq": seq,
                "live_text": text,
                "turn_completed": completed,
            },
        )

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="pi")
        batch = [event(session.id, 0, 1, "partial"), event(session.id, 10, 2, "partial answer", completed=True)]
        assert ingest_runtime_events(db, batch).accepted == 2
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "pi_helm_channel"
    assert preview.text == "partial answer"
    assert preview.provisional_complete is True


def test_antigravity_helm_stream_projects_live_text_and_completion(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "antigravity_helm_stream.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def event(session_id, offset_ms, seq, text, completed=False):
        return RuntimeEventIngest(
            runtime_key=f"antigravity:{session_id}",
            session_id=session_id,
            run_id="00000000-0000-0000-0000-000000000001",
            provider="antigravity",
            device_id="cinder",
            source="antigravity_helm_db",
            kind="progress_signal",
            occurred_at=now + timedelta(milliseconds=offset_ms),
            dedupe_key=f"antigravity-helm-progress:{session_id}:conv:1:{seq}",
            payload={
                "progress_kind": "antigravity_helm_stream",
                "turn_id": "conv:1",
                "seq": seq,
                "live_text": text,
                "turn_completed": completed,
            },
        )

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="antigravity")
        batch = [event(session.id, 0, 1, "partial"), event(session.id, 10, 2, "partial answer", completed=True)]
        assert ingest_runtime_events(db, batch).accepted == 2
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "antigravity_helm_db"
    assert preview.text == "partial answer"
    assert preview.provisional_complete is True


def test_claude_helm_stream_projects_live_text_per_message_and_completion(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "claude_helm_stream.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def event(session_id, offset_ms, turn_id, seq, text, completed=False, source="claude_helm_channel"):
        return RuntimeEventIngest(
            runtime_key=f"claude:{session_id}",
            session_id=session_id,
            run_id="00000000-0000-0000-0000-000000000001",
            provider="claude",
            device_id="cinder",
            source=source,
            kind="progress_signal",
            occurred_at=now + timedelta(milliseconds=offset_ms),
            dedupe_key=f"claude-progress:{session_id}:{turn_id}:{seq}",
            payload={
                "progress_kind": "claude_helm_stream",
                "turn_id": turn_id,
                "seq": seq,
                "live_text": text,
                "turn_completed": completed,
            },
        )

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="claude")
        batch = [
            event(session.id, 0, "run:1:1", 1, "before the tool"),
            event(session.id, 10, "run:1:2", 1, "partial"),
            event(session.id, 20, "run:1:2", 2, "partial answer"),
            event(session.id, 30, "run:1:2", 3, "partial answer", completed=True),
        ]
        assert ingest_runtime_events(db, batch).accepted == 4
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "claude_helm_channel"
    assert row.turn_key == f"claude_helm_channel:{session.id}:unknown-thread:run:1:2"
    # The second message replaced the first rather than extending it.
    assert preview.text == "partial answer"
    assert preview.provisional_complete is True


def test_claude_live_text_is_published_only_from_the_helm_channel_source(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "claude_helm_source.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def event(session_id, source, progress_kind):
        return RuntimeEventIngest(
            runtime_key=f"claude:{session_id}",
            session_id=session_id,
            run_id="00000000-0000-0000-0000-000000000001",
            provider="claude",
            device_id="cinder",
            source=source,
            kind="progress_signal",
            occurred_at=now,
            dedupe_key=f"claude-progress:{session_id}:{source}:{progress_kind}",
            payload={"progress_kind": progress_kind, "turn_id": "t", "seq": 1, "live_text": "text"},
        )

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="claude")
        ingest_runtime_events(
            db,
            [
                event(session.id, "claude_hook", "claude_helm_stream"),
                event(session.id, "claude_helm_channel", "something_else"),
            ],
        )
        db.commit()
        assert db.get(SessionLivePreview, session.id) is None


def test_omp_print_stream_projects_partial_and_settled_assistant_message(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "omp_print_stream.db")
    now = datetime(2026, 9, 7, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="omp")
        partial = _omp_event(
            session_id=session.id,
            occurred_at=now,
            seq=1,
            live_text="partial answer",
            raw_event={
                "type": "message_update",
                "assistantMessageEvent": {"type": "text_delta", "delta": "partial answer"},
            },
        )
        settled = _omp_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=10),
            seq=2,
            live_text="final answer",
            raw_event={
                "type": "message_end",
                "message": {
                    "id": "omp-assistant-1",
                    "role": "assistant",
                    "content": [{"type": "text", "text": "final answer"}],
                    "stopReason": "stop",
                },
            },
        )

        assert ingest_runtime_events(db, [partial, settled]).accepted == 2
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.source == "omp_print"
    assert row.turn_key == f"omp_print:{session.id}:omp-thread-1:omp-turn-1#1"
    assert preview.text == "final answer"
    assert preview.provisional_complete is True


def test_runtime_ingest_materializes_latest_live_preview_projection(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "latest_live_preview.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))

        result = ingest_runtime_events(
            db,
            [
                _bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="hel"),
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(milliseconds=20),
                    seq=2,
                    live_text="hello",
                ),
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(milliseconds=40),
                    seq=2,
                    live_text="hello",
                ),
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 2
    assert result.duplicates == 1
    assert row is not None
    assert row.preview_text == "hello"
    assert row.seq == 2
    assert row.turn_key == f"codex_bridge_live:{session.id}:thread-1:turn-1"
    assert row.provisional_cursor == f"codex_bridge_live:{session.id}:thread-1:turn-1:2"
    assert row.provisional_complete == 0
    assert row.last_observation_id.endswith(f"bridge:live:{session.id}:thread-1:turn-1:legacy:2:hello")
    assert preview.text == "hello"
    assert preview.provisional_complete is False


def test_pi_print_stream_projects_partial_native_tools_and_final_message(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "pi_print_stream.db")
    now = datetime(2026, 9, 7, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="pi")
        partial = _pi_event(
            session_id=session.id,
            occurred_at=now,
            seq=1,
            item_id="assistant-1",
            live_text="partial answer",
            raw_event={"type": "message_update", "assistantMessageEvent": {"type": "text_delta", "delta": "partial"}},
        )
        assert ingest_runtime_events(db, [partial]).accepted == 1
        assert db.get(SessionLivePreview, session.id).preview_text == "partial answer"
        first_final = _pi_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=10),
            seq=2,
            item_id="assistant-1",
            live_text="first complete answer",
            raw_event={
                "type": "message_end",
                "message": {"id": "assistant-1", "role": "assistant", "content": [{"type": "text", "text": "first complete answer"}]},
            },
        )
        assert ingest_runtime_events(db, [first_final]).accepted == 1
        assert db.get(SessionLivePreview, session.id).preview_text == "first complete answer"

        failed_tool = _pi_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=20),
            seq=3,
            item_id="tool-1",
            raw_event={
                "type": "tool_execution_start",
                "toolCallId": "tool-1",
                "toolName": "read",
                "args": {"path": "missing.txt"},
            },
        )
        failed_result = _pi_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=40),
            seq=4,
            item_id="tool-1",
            raw_event={
                "type": "tool_execution_end",
                "toolCallId": "tool-1",
                "toolName": "read",
                "result": "No such file",
                "isError": True,
            },
        )
        ingest_runtime_events(db, [failed_tool, failed_result])
        tool_preview = load_session_live_preview_map(db, [session.id])[str(session.id)]
        assert tool_preview.tool_call_id == "tool-1"
        assert tool_preview.tool_name == "read"
        assert tool_preview.tool_input_json == {"path": "missing.txt"}
        assert tool_preview.tool_output_text == "No such file"
        assert tool_preview.tool_call_state == "failed"
        assert tool_preview.provisional_complete is True

        final = _pi_event(
            session_id=session.id,
            occurred_at=now + timedelta(milliseconds=60),
            seq=5,
            item_id="assistant-2",
            live_text="final answer",
            raw_event={
                "type": "message_end",
                "message": {"id": "assistant-2", "role": "assistant", "content": [{"type": "text", "text": "final answer"}]},
            },
        )
        replay = final.model_copy(update={"dedupe_key": final.dedupe_key})
        result = ingest_runtime_events(db, [final, replay])
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 1
    assert result.duplicates == 1
    assert row is not None
    assert row.turn_key == f"pi_print:{session.id}:pi-thread-1:pi-turn-1#assistant-2"
    assert preview.text == "final answer"
    assert preview.provisional_complete is True


def test_pi_print_preview_is_not_resurrected_after_archive_replacement(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "pi_print_archive_replacement.db")
    now = datetime(2026, 9, 7, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="pi")
        ingest_runtime_events(
            db,
            [
                _pi_event(
                    session_id=session.id,
                    occurred_at=now,
                    seq=1,
                    item_id="assistant-1",
                    live_text="streamed before archive",
                    raw_event={"type": "message_update", "message": {"id": "assistant-1"}},
                )
            ],
        )
        assert supersede_session_live_preview(
            db,
            session_id=session.id,
            durable_at=now + timedelta(seconds=1),
            durable_event_id=99,
        )
        ingest_runtime_events(
            db,
            [
                _pi_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=2),
                    seq=2,
                    item_id="assistant-1",
                    live_text="late replay of archived turn",
                    raw_event={
                        "type": "message_end",
                        "message": {"id": "assistant-1", "content": [{"type": "text", "text": "late replay"}]},
                    },
                )
            ],
        )
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview_map = load_session_live_preview_map(db, [session.id])

    assert row is not None
    assert row.superseded_at is not None
    assert row.preview_text == "streamed before archive"
    assert preview_map == {}


def test_console_tool_event_materializes_truthful_live_tool_preview(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "console_tool_preview.db")
    now = datetime(2026, 7, 16, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        event = RuntimeEventIngest(
            runtime_key=f"codex:{session.id}",
            session_id=session.id,
            thread_id=None,
            run_id=None,
            provider="codex",
            device_id="cinder",
            source="codex_console_live",
            kind="progress_signal",
            occurred_at=now,
            dedupe_key="console:tool:run-1:exec-1:2",
            payload={
                "progress_kind": "console_live_tool_item",
                "turn_id": "turn-1",
                "item_id": "exec-1",
                "seq": 2,
                "command": "pwd",
                "output": "/tmp/project\n",
                "status": "completed",
                "completed": True,
            },
        )
        result = ingest_runtime_events(db, [event])
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 1
    assert preview.text == "/tmp/project"
    assert preview.tool_name == "exec"
    assert preview.tool_input_json == {"command": "pwd"}
    assert preview.tool_output_text == "/tmp/project\n"
    assert preview.tool_call_id == "exec-1"
    assert preview.tool_call_state == "completed"
    assert preview.provisional_complete is True


def _cursor_stream_event(session_id, thread_id, *, seq: int, raw: dict, at: datetime, live_text=None, completed=False):
    payload = {"progress_kind": "cursor_print_stream", "thread_id": str(thread_id), "turn_id": "turn-1", "seq": seq, "event": raw}
    if live_text is not None:
        payload["item_id"] = "run-1:assistant:1"
        payload["live_text"] = live_text
    if completed:
        payload["completed"] = True
    return RuntimeEventIngest(
        runtime_key=f"cursor:{session_id}",
        session_id=session_id,
        thread_id=thread_id,
        provider="cursor",
        device_id="cinder",
        source="cursor_print",
        kind="progress_signal",
        occurred_at=at,
        dedupe_key=f"cursor:run-1:{seq}",
        payload=payload,
    )


def _cursor_text(text: str, **extra) -> dict:
    return {"type": "assistant", "message": {"content": [{"type": "text", "text": text}]}, **extra}


def test_cursor_print_partial_output_accumulates_into_one_preview_that_ends_complete(tmp_path):
    """`--stream-partial-output` deltas, which the engine accumulates into `live_text`, are the live preview; the final
    `result` (every message joined) is not."""

    SessionLocal = _make_sessionmaker(tmp_path, "cursor_print_assistant.db")
    now = datetime(2026, 7, 17, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="cursor")
        thread_id = uuid4()
        events = [
            _cursor_stream_event(session.id, thread_id, seq=2, raw=_cursor_text("native ", timestamp_ms=1), at=now, live_text="native "),
            _cursor_stream_event(
                session.id,
                thread_id,
                seq=3,
                raw=_cursor_text("Cursor reply", timestamp_ms=2),
                at=now + timedelta(milliseconds=10),
                live_text="native Cursor reply",
            ),
            _cursor_stream_event(
                session.id,
                thread_id,
                seq=4,
                raw=_cursor_text("native Cursor reply"),
                at=now + timedelta(milliseconds=20),
                live_text="native Cursor reply",
                completed=True,
            ),
            _cursor_stream_event(
                session.id,
                thread_id,
                seq=5,
                raw={"type": "result", "subtype": "success", "result": "earlier message native Cursor reply"},
                at=now + timedelta(milliseconds=30),
            ),
        ]
        result = ingest_runtime_events(db, events)
        db.commit()
        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 4
    assert preview.text == "native Cursor reply"
    assert row is not None
    assert row.thread_id == str(thread_id)
    assert preview.provisional_complete is True
    assert row.source == "cursor_print"


def test_cursor_print_stream_is_published_live_as_it_grows():
    """The host's immediate publish used to skip Cursor reply text (no `live_text` and not one of the print sources it
    read), so a Cursor Console turn streamed no preview at all."""

    from zerg.routers.runtime import _is_bridge_live_transcript_event
    from zerg.routers.runtime import _live_transcript_preview_payload

    now = datetime(2026, 12, 8, 12, 0, tzinfo=timezone.utc)
    session_id, thread_id = uuid4(), uuid4()
    first = _cursor_stream_event(session_id, thread_id, seq=2, raw=_cursor_text("Hello", timestamp_ms=1), at=now, live_text="Hello")
    assert _is_bridge_live_transcript_event(first)
    preview = _live_transcript_preview_payload(first, now=now)
    assert preview is not None
    assert (preview["text"], preview["kind"], preview["is_complete"]) == ("Hello", "reply", False)
    later = _live_transcript_preview_payload(
        _cursor_stream_event(session_id, thread_id, seq=3, raw=_cursor_text(" world", timestamp_ms=2), at=now, live_text="Hello world"),
        now=now,
    )
    assert later is not None and later["text"] == "Hello world" and later["content_cursor"] != preview["content_cursor"]
    done = _live_transcript_preview_payload(
        _cursor_stream_event(
            session_id, thread_id, seq=4, raw=_cursor_text("Hello world"), at=now, live_text="Hello world", completed=True
        ),
        now=now,
    )
    assert done is not None and done["is_complete"] is True
    result = _cursor_stream_event(
        session_id, thread_id, seq=5, raw={"type": "result", "subtype": "success", "result": "Hello world"}, at=now
    )
    assert _live_transcript_preview_payload(result, now=now) is None
    # An engine that predates live_text posts each whole message, which is still its own preview.
    whole = _cursor_stream_event(session_id, thread_id, seq=6, raw=_cursor_text("Whole message"), at=now)
    assert _live_transcript_preview_payload(whole, now=now)["text"] == "Whole message"


def test_cursor_print_tool_event_materializes_live_tool_preview(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "cursor_print_tool.db")
    now = datetime(2026, 7, 17, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="cursor")
        thread_id = uuid4()
        run_id = uuid4()
        event = RuntimeEventIngest(
            runtime_key=f"cursor:{session.id}",
            session_id=session.id,
            thread_id=thread_id,
            run_id=run_id,
            provider="cursor",
            device_id="cinder",
            source="cursor_print",
            kind="progress_signal",
            occurred_at=now,
            dedupe_key="cursor:run-1:3",
            payload={
                "progress_kind": "cursor_print_stream",
                "thread_id": str(thread_id),
                "turn_id": "turn-1",
                "seq": 3,
                "event": {
                    "type": "tool_call",
                    "subtype": "completed",
                    "call_id": "call-1",
                    "tool_call": {
                        "shellToolCall": {
                            "args": {"command": "pwd"},
                            "result": {"success": {"stdout": "/tmp/project\n"}},
                        }
                    },
                },
            },
        )
        result = ingest_runtime_events(db, [event])
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 1
    assert preview.text == "/tmp/project"
    assert preview.tool_name == "Shell"
    assert preview.tool_input_json == {"command": "pwd"}
    assert preview.tool_output_text == "/tmp/project\n"
    assert preview.tool_call_id == "call-1"
    assert preview.tool_call_state == "completed"
    assert preview.provisional_complete is True


def test_opencode_run_text_event_materializes_live_preview(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "opencode_run_text.db")
    now = datetime(2026, 7, 18, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="opencode")
        thread_id = uuid4()
        event = RuntimeEventIngest(
            runtime_key=f"opencode:{session.id}",
            session_id=session.id,
            thread_id=thread_id,
            run_id=uuid4(),
            provider="opencode",
            device_id="cinder",
            source="opencode_run",
            kind="progress_signal",
            occurred_at=now,
            dedupe_key="opencode:run-1:1",
            payload={
                "progress_kind": "opencode_run_stream",
                "thread_id": str(thread_id),
                "turn_id": "turn-1",
                "seq": 1,
                "event": {
                    "type": "text",
                    "sessionID": "ses_native",
                    "part": {"type": "text", "text": "native OpenCode reply"},
                },
            },
        )
        result = ingest_runtime_events(db, [event])
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 1
    assert preview.text == "native OpenCode reply"


def test_opencode_run_tool_event_materializes_live_tool_preview(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "opencode_run_tool.db")
    now = datetime(2026, 7, 18, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="opencode")
        event = RuntimeEventIngest(
            runtime_key=f"opencode:{session.id}",
            session_id=session.id,
            thread_id=uuid4(),
            run_id=uuid4(),
            provider="opencode",
            device_id="cinder",
            source="opencode_run",
            kind="progress_signal",
            occurred_at=now,
            dedupe_key="opencode:run-1:2",
            payload={
                "progress_kind": "opencode_run_stream",
                "turn_id": "turn-1",
                "seq": 2,
                "event": {
                    "type": "tool_use",
                    "sessionID": "ses_native",
                    "part": {
                        "type": "tool",
                        "tool": "bash",
                        "callID": "call-1",
                        "state": {
                            "status": "completed",
                            "input": {"command": "pwd"},
                            "output": "/tmp/project\n",
                        },
                    },
                },
            },
        )
        result = ingest_runtime_events(db, [event])
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 1
    assert preview.text == "/tmp/project"
    assert preview.tool_name == "bash"
    assert preview.tool_input_json == {"command": "pwd"}
    assert preview.tool_output_text == "/tmp/project\n"
    assert preview.tool_call_id == "call-1"
    assert preview.tool_call_state == "completed"


def test_projection_keeps_higher_seq_for_same_turn(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "same_turn_ordering.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))

        ingest_runtime_events(
            db,
            [
                _bridge_event(session_id=session.id, occurred_at=now, seq=4, live_text="newer by seq"),
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=1),
                    seq=3,
                    live_text="older seq later clock",
                ),
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)

    assert row is not None
    assert row.seq == 4
    assert row.preview_text == "newer by seq"


def test_projection_resets_seq_on_new_turn_when_observed_later(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "new_turn.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))

        ingest_runtime_events(
            db,
            [
                _bridge_event(session_id=session.id, occurred_at=now, seq=99, live_text="old turn", turn_id="turn-1"),
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=1),
                    seq=1,
                    live_text="new turn",
                    turn_id="turn-2",
                    turn_completed=True,
                ),
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.seq == 1
    assert row.turn_key == f"codex_bridge_live:{session.id}:thread-1:turn-2"
    assert row.preview_text == "new turn"
    assert preview.provisional_complete is True


def test_projection_treats_new_item_as_new_preview_even_with_same_turn(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "same_turn_new_item.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))

        ingest_runtime_events(
            db,
            [
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now,
                    seq=1,
                    item_id="item-1",
                    item_seq=1,
                    live_text="first assistant message",
                ),
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(milliseconds=20),
                    seq=2,
                    item_id="item-2",
                    item_seq=1,
                    live_text="second assistant message",
                ),
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert row is not None
    assert row.seq == 2
    assert row.turn_key == f"codex_bridge_live:{session.id}:thread-1:turn-1#item-2"
    assert row.provisional_cursor == f"codex_bridge_live:{session.id}:thread-1:turn-1#item-2:2"
    assert row.preview_text == "second assistant message"
    assert "first assistant message" not in row.preview_text
    assert preview.text == "second assistant message"


def test_projection_ignores_empty_live_text(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "empty_live_text.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))

        result = ingest_runtime_events(
            db,
            [_bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="  ")],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview_map = load_session_live_preview_map(db, [session.id])

    assert result.accepted == 1
    assert row is None
    assert preview_map == {}


def test_superseded_projection_row_is_retained_but_not_loaded(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "superseded.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [_bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="live text")],
        )

        superseded = supersede_session_live_preview(
            db,
            session_id=session.id,
            durable_at=now + timedelta(seconds=5),
            durable_event_id=123,
        )
        hidden_preview_map = load_session_live_preview_map(db, [session.id])

        ingest_runtime_events(
            db,
            [
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=10),
                    seq=1,
                    live_text="fresh turn",
                    turn_id="turn-2",
                )
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert superseded is True
    assert hidden_preview_map == {}
    assert row is not None
    assert row.superseded_at is None
    assert row.superseded_by_event_id is None
    assert row.superseded_reason is None
    assert preview.text == "fresh turn"


def test_late_same_turn_delta_does_not_resurrect_superseded_projection(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "late_superseded_same_turn.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [_bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="live before durable")],
        )
        supersede_session_live_preview(
            db,
            session_id=session.id,
            durable_at=now + timedelta(seconds=5),
            durable_event_id=123,
        )

        ingest_runtime_events(
            db,
            [
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=2),
                    seq=2,
                    live_text="late stale same turn",
                )
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview_map = load_session_live_preview_map(db, [session.id])

    assert row is not None
    assert row.preview_text == "live before durable"
    assert row.superseded_at is not None
    assert preview_map == {}


def test_late_cross_turn_delta_does_not_resurrect_superseded_projection(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "late_superseded_cross_turn.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [_bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="live before durable")],
        )
        supersede_session_live_preview(
            db,
            session_id=session.id,
            durable_at=now + timedelta(seconds=5),
            durable_event_id=123,
        )

        ingest_runtime_events(
            db,
            [
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=2),
                    seq=1,
                    live_text="late stale cross turn",
                    turn_id="turn-2",
                )
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview_map = load_session_live_preview_map(db, [session.id])

    assert row is not None
    assert row.preview_text == "live before durable"
    assert row.superseded_at is not None
    assert preview_map == {}


def test_late_terminal_for_current_run_settles_after_newer_signal(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "late_terminal_same_run.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)
    run_id = str(uuid4())

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [
                _phase_event(session_id=session.id, occurred_at=now, run_id=run_id),
                _phase_event(session_id=session.id, occurred_at=now + timedelta(seconds=10), run_id=run_id),
                RuntimeEventIngest(
                    runtime_key=f"codex:{session.id}",
                    session_id=session.id,
                    run_id=run_id,
                    provider="codex",
                    device_id="cinder",
                    source="codex_bridge",
                    kind="terminal_signal",
                    occurred_at=now + timedelta(seconds=5),
                    dedupe_key=f"terminal:{session.id}:{run_id}",
                    payload={"terminal_state": "run_completed"},
                ),
            ],
        )
        db.commit()

        state = db.query(LiveRuntimeState).filter(LiveRuntimeState.runtime_key == f"codex:{session.id}").one()

    assert state.phase == "finished"
    assert state.terminal_state == "run_completed"


def test_late_terminal_for_old_run_does_not_clobber_newer_run(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "late_terminal_old_run.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)
    old_run_id = str(uuid4())
    new_run_id = str(uuid4())

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [
                _phase_event(session_id=session.id, occurred_at=now, run_id=old_run_id),
                _phase_event(session_id=session.id, occurred_at=now + timedelta(seconds=10), run_id=new_run_id),
                RuntimeEventIngest(
                    runtime_key=f"codex:{session.id}",
                    session_id=session.id,
                    run_id=old_run_id,
                    provider="codex",
                    device_id="cinder",
                    source="codex_bridge",
                    kind="terminal_signal",
                    occurred_at=now + timedelta(seconds=5),
                    dedupe_key=f"terminal:{session.id}:{old_run_id}",
                    payload={"terminal_state": "run_completed"},
                ),
            ],
        )
        db.commit()

        state = db.query(LiveRuntimeState).filter(LiveRuntimeState.runtime_key == f"codex:{session.id}").one()

    assert str(state.run_id) == new_run_id
    assert state.terminal_state is None
    assert state.phase == "running"


def test_later_same_turn_delta_does_not_resurrect_superseded_projection(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "late_superseded_same_turn_after_terminal.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(
            db,
            [_bridge_event(session_id=session.id, occurred_at=now, seq=1, live_text="live before durable")],
        )
        supersede_session_live_preview(
            db,
            session_id=session.id,
            durable_at=now + timedelta(seconds=5),
            durable_event_id=456,
        )

        ingest_runtime_events(
            db,
            [
                _bridge_event(
                    session_id=session.id,
                    occurred_at=now + timedelta(seconds=10),
                    seq=2,
                    live_text="late same-turn preview",
                )
            ],
        )
        db.commit()

        row = db.get(SessionLivePreview, session.id)
        preview_map = load_session_live_preview_map(db, [session.id])

    assert row is not None
    assert row.preview_text == "live before durable"
    assert row.superseded_at is not None
    assert row.superseded_by_event_id == 456
    assert preview_map == {}


def test_an_event_the_reducer_ignores_is_not_a_write_to_the_runtime_row(tmp_path):
    """SQLite returns naive datetimes; assigning the same aware instant must not count as a change.

    A change would UPDATE the row and stamp ``updated_at``, which run liveness
    reads, so a replay would renew liveness it has no new evidence for.
    """
    SessionLocal = _make_sessionmaker(tmp_path, "ignored_event_no_write.db")
    now = datetime(2026, 5, 27, 12, 0, tzinfo=timezone.utc)
    run_id = str(uuid4())

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1))
        ingest_runtime_events(db, [_phase_event(session_id=session.id, occurred_at=now, run_id=run_id)])
        db.commit()

        # Same phase at the same instant under a new dedupe key: the reducer has
        # nothing to change. (Re-sending the same key is deduplicated earlier.)
        state = db.query(LiveRuntimeState).filter(LiveRuntimeState.runtime_key == f"codex:{session.id}").one()
        again = _phase_event(session_id=session.id, occurred_at=now, run_id=run_id)
        again.dedupe_key = f"{again.dedupe_key}:again"
        result = ingest_runtime_events(db, [again])

        # No query between the ingest and this check: a query would autoflush
        # the pending UPDATE and hide it.
        assert result.ignored == 1
        assert not db.is_modified(state)


def _antigravity_event(*, session_id, now: datetime, seq: int, item_id: str, payload: dict) -> RuntimeEventIngest:
    return RuntimeEventIngest(
        runtime_key=f"antigravity:{session_id}",
        session_id=session_id,
        thread_id=None,
        run_id=None,
        provider="antigravity",
        device_id="cinder",
        source="antigravity_acp",
        kind="progress_signal",
        occurred_at=now,
        dedupe_key=f"antigravity-acp:{session_id}:run-1:live:{seq}",
        payload={"turn_id": "turn-1", "item_id": item_id, "seq": seq, **payload},
    )


def test_antigravity_acp_step_text_materializes_and_replaces_with_the_longer_text(tmp_path):
    from zerg.routers.runtime import _is_bridge_live_transcript_event
    from zerg.routers.runtime import _live_transcript_preview_payload

    SessionLocal = _make_sessionmaker(tmp_path, "antigravity_acp_text.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="antigravity")
        events = [
            _antigravity_event(
                session_id=session.id,
                now=now + timedelta(seconds=seq),
                seq=seq,
                item_id="run-1:step:1",
                payload={"progress_kind": "bridge_live_transcript_delta", "live_text": text, "delta": text[-1:]},
            )
            for seq, text in ((1, "LHPACE0000"), (2, "LHPACE0000 birch"), (3, "LHPACE0000 birch cedar\n"))
        ]
        assert all(_is_bridge_live_transcript_event(event) for event in events)
        published = _live_transcript_preview_payload(events[-1], now=now)
        result = ingest_runtime_events(db, events)
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert result.accepted == 3
    assert published is not None and published["text"] == "LHPACE0000 birch cedar"
    assert preview.text == "LHPACE0000 birch cedar"
    assert preview.tool_name is None


def test_antigravity_acp_tool_step_materializes_command_then_output(tmp_path):
    SessionLocal = _make_sessionmaker(tmp_path, "antigravity_acp_tool.db")
    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    with SessionLocal() as db:
        session = _seed_session(db, started_at=now - timedelta(minutes=1), provider="antigravity")
        running = _antigravity_event(
            session_id=session.id,
            now=now,
            seq=1,
            item_id="run-1:step:2",
            payload={
                "progress_kind": "console_live_tool_item",
                "command": "sleep 1; echo hi",
                "output": "",
                "status": "running",
                "completed": False,
            },
        )
        done = _antigravity_event(
            session_id=session.id,
            now=now + timedelta(seconds=1),
            seq=2,
            item_id="run-1:step:2",
            payload={
                "progress_kind": "console_live_tool_item",
                "command": "sleep 1; echo hi",
                "output": "hi\r\n",
                "status": "completed",
                "completed": True,
            },
        )
        ingest_runtime_events(db, [running])
        db.commit()
        first = load_session_live_preview_map(db, [session.id])[str(session.id)]
        ingest_runtime_events(db, [done])
        db.commit()
        preview = load_session_live_preview_map(db, [session.id])[str(session.id)]

    assert first.tool_call_state == "running"
    assert first.text == "sleep 1; echo hi"
    assert preview.tool_name == "exec"
    assert preview.tool_input_json == {"command": "sleep 1; echo hi"}
    assert preview.tool_output_text == "hi\r\n"
    assert preview.tool_call_state == "completed"


def test_antigravity_events_from_another_source_are_not_live_previews(tmp_path):
    from zerg.routers.runtime import _is_bridge_live_transcript_event

    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)
    event = _antigravity_event(
        session_id=uuid4(),
        now=now,
        seq=1,
        item_id="run-1:step:1",
        payload={"progress_kind": "bridge_live_transcript_delta", "live_text": "x"},
    )
    assert _is_bridge_live_transcript_event(event)
    assert not _is_bridge_live_transcript_event(event.model_copy(update={"source": "antigravity_hook"}))


def _opencode_event(source: str, payload: dict, *, seq: int = 1) -> RuntimeEventIngest:
    session_id = uuid4()
    return RuntimeEventIngest(
        runtime_key=f"opencode:{session_id}",
        session_id=session_id,
        thread_id=uuid4(),
        run_id=uuid4(),
        provider="opencode",
        device_id="cinder",
        source=source,
        kind="progress_signal",
        occurred_at=datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc),
        dedupe_key=f"opencode:{seq}",
        payload=payload,
    )


def test_opencode_console_text_is_published_live_and_other_parts_are_not():
    """The host's immediate publish builds the preview from the engine's nested `event`.

    It used to read only `live_text` for every provider but Pi and OMP, so 249
    posted OpenCode Console events produced no published preview at all.
    """
    from zerg.routers.runtime import _is_bridge_live_transcript_event
    from zerg.routers.runtime import _live_transcript_preview_payload

    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def stream(part: dict) -> RuntimeEventIngest:
        return _opencode_event(
            "opencode_run",
            {"progress_kind": "opencode_run_stream", "turn_id": "turn-1", "seq": 3, "event": {"type": "text", "part": part}},
        )

    text = stream({"type": "text", "text": "reply so far"})
    assert _is_bridge_live_transcript_event(text)
    preview = _live_transcript_preview_payload(text, now=now)
    assert preview is not None
    assert preview["text"] == "reply so far"
    assert preview["event_origin"] == "live_provisional"
    assert preview["tool_name"] is None
    # Reasoning is never reply text.
    assert _live_transcript_preview_payload(stream({"type": "reasoning", "text": "thinking"}), now=now) is None


def test_opencode_helm_stream_is_published_live_per_message():
    from zerg.routers.runtime import _is_bridge_live_transcript_event
    from zerg.routers.runtime import _live_transcript_preview_payload

    now = datetime(2026, 11, 11, 12, 0, tzinfo=timezone.utc)

    def helm(message_id: str, seq: int, text: str) -> RuntimeEventIngest:
        return _opencode_event(
            "opencode_server_bridge",
            {"progress_kind": "opencode_helm_stream", "turn_id": message_id, "seq": seq, "live_text": text, "turn_completed": False},
            seq=seq,
        )

    first = helm("msg_a", 4, "Hello wor")
    assert _is_bridge_live_transcript_event(first)
    preview = _live_transcript_preview_payload(first, now=now)
    assert preview is not None and preview["text"] == "Hello wor"
    later = _live_transcript_preview_payload(helm("msg_a", 9, "Hello world"), now=now)
    assert later is not None and later["text"] == "Hello world"
    # A second message of the turn has its own cursor, so it does not overwrite the first.
    other = _live_transcript_preview_payload(helm("msg_b", 10, "Next"), now=now)
    assert other is not None and other["content_cursor"] != later["content_cursor"]
    assert _live_transcript_preview_payload(helm("msg_a", 11, "  "), now=now) is None


def _claude_stream_event(*, session_id, seq: int, raw: dict, live_text=None, completed=False) -> RuntimeEventIngest:
    payload = {
        "progress_kind": "claude_print_stream",
        "thread_id": "claude-thread-1",
        "turn_id": "claude-turn-1",
        "seq": seq,
        "event": {"type": "stream_event", "event": raw},
    }
    if live_text is not None:
        payload["item_id"] = "run-1:assistant:1"
        payload["live_text"] = live_text
    if completed:
        payload["completed"] = True
    return RuntimeEventIngest(
        runtime_key=f"claude:{session_id}",
        session_id=session_id,
        provider="claude",
        device_id="cinder",
        source="claude_print",
        kind="progress_signal",
        occurred_at=datetime.now(timezone.utc),
        dedupe_key=f"claude:stream:{session_id}:{seq}",
        payload=payload,
    )


def test_claude_print_live_text_accumulates_into_one_preview_that_ends_complete():
    from zerg.services.session_live_previews import is_claude_print_live_text_event
    from zerg.services.session_live_previews import preview_payload_from_runtime_event

    session_id = uuid4()
    delta = {"type": "content_block_delta", "delta": {"type": "text_delta"}}
    events = [
        _claude_stream_event(session_id=session_id, seq=2, raw=delta, live_text="Hello"),
        _claude_stream_event(session_id=session_id, seq=3, raw=delta, live_text="Hello, world"),
        _claude_stream_event(session_id=session_id, seq=4, raw={"type": "message_stop"}, live_text="Hello, world", completed=True),
    ]
    previews = [preview_payload_from_runtime_event(event, observation_id=f"o{i}") for i, event in enumerate(events)]
    assert [p["text"] for p in previews] == ["Hello", "Hello, world", "Hello, world"]
    assert [p["is_complete"] for p in previews] == [False, False, True]
    # One item: every update carries the same cursor key, so each replaces the last.
    assert len({p["content_cursor"].rsplit(":", 1)[0] for p in previews}) == 1
    assert all(p["role"] == "assistant" and p["tool_name"] is None for p in previews)

    # Lines without accumulated reply text (thinking deltas, message_start) are not previews.
    thinking = _claude_stream_event(session_id=session_id, seq=1, raw={"type": "content_block_delta", "delta": {"type": "thinking_delta"}})
    assert not is_claude_print_live_text_event(thinking)
    assert preview_payload_from_runtime_event(thinking, observation_id="t") is None


def _console_thinking_event(*, provider: str, session_id, seq: int, text: str, labelled: bool = True) -> RuntimeEventIngest:
    """What the OMP or Pi Console engine posts through the status slot for the model's thinking."""

    source = f"{provider}_print"
    payload = {
        "progress_kind": f"{source}_stream",
        "turn_id": "console-turn-1",
        "seq": seq,
        "run_id": "00000000-0000-0000-0000-000000000001",
        "live_text": text,
        "turn_completed": False,
        "managed_transport": source,
    }
    if labelled:
        payload["preview_kind"] = "thinking"
    return RuntimeEventIngest(
        runtime_key=f"{provider}:{session_id}",
        session_id=session_id,
        run_id="00000000-0000-0000-0000-000000000001",
        provider=provider,
        device_id="cinder",
        source=source,
        kind="progress_signal",
        occurred_at=datetime.now(timezone.utc),
        dedupe_key=f"{source}:thinking:{session_id}:{seq}",
        payload=payload,
    )


@pytest.mark.parametrize("provider", ["omp", "pi"])
def test_console_thinking_post_is_read_as_thinking_never_as_reply(provider):
    from zerg.services.session_live_previews import PREVIEW_KIND_REPLY
    from zerg.services.session_live_previews import PREVIEW_KIND_THINKING
    from zerg.services.session_live_previews import live_preview_candidate_from_runtime_event

    session_id = uuid4()
    candidate = live_preview_candidate_from_runtime_event(
        _console_thinking_event(provider=provider, session_id=session_id, seq=7, text="weighing the options"),
        observation_id="obs-1",
    )
    assert candidate is not None
    assert candidate.kind == PREVIEW_KIND_THINKING
    assert candidate.kind != PREVIEW_KIND_REPLY
    assert candidate.preview_text == "weighing the options"
    assert candidate.source == f"{provider}_print"
    # The same post without its label is not thinking: it falls through to the stream reader, which has no `event` to read.
    unlabelled = live_preview_candidate_from_runtime_event(
        _console_thinking_event(provider=provider, session_id=session_id, seq=8, text="x", labelled=False),
        observation_id="obs-2",
    )
    assert unlabelled is None or unlabelled.kind != PREVIEW_KIND_THINKING
