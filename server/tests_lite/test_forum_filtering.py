"""Tests for presence signal handling on live sessions."""

import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace

from fastapi.testclient import TestClient

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from sqlalchemy.orm import Session as SqlSession

from zerg.catalogd.schema import create_catalog_engine
from zerg.database import Base
from zerg.database import get_db
from zerg.database import initialize_live_database
from zerg.database import live_store_configured
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.dependencies.agents_auth import verify_agents_token
from zerg.models.agents import AgentSession
from zerg.models.live_store import LiveRuntimeState
from zerg.services.catalogd_supervisor import catalogd_paths
from zerg.services.session_hot_cards import upsert_timeline_card_from_session


def _make_db(tmp_path, name="forum.db"):
    db_path = tmp_path / name
    engine = make_engine(f"sqlite:///{db_path}")
    Base.metadata.create_all(bind=engine)
    initialize_live_database(engine)
    return make_sessionmaker(engine)


def _seed(
    factory,
    provider_session_id=None,
    *,
    started_at=None,
    project=None,
    last_user_message_preview=None,
    last_assistant_message_preview=None,
):
    db = factory()
    session_started_at = started_at or datetime.now(timezone.utc)
    s = AgentSession(
        provider="claude",
        environment="production",
        started_at=session_started_at,
        ended_at=None,
        project=project,
        user_messages=2,
        assistant_messages=2,
        tool_calls=0,
        last_user_message_preview=last_user_message_preview,
        last_assistant_message_preview=last_assistant_message_preview,
    )
    db.add(s)
    db.flush()
    upsert_timeline_card_from_session(db, s)
    db.commit()
    db.refresh(s)
    sid = str(s.id)
    db.close()
    return sid


def _client(factory):
    from zerg.main import api_app

    def override():
        d = factory()
        try:
            yield d
        finally:
            d.close()

    def override_verify_agents_token():
        return SimpleNamespace(device_id="forum-filtering", id="token-1", owner_id=1)

    api_app.dependency_overrides[get_db] = override
    api_app.dependency_overrides[verify_agents_token] = override_verify_agents_token
    return TestClient(api_app)


def _get_presence_row(factory, session_id):
    """Return (phase, active_tool) from canonical runtime state."""
    db = factory()
    try:
        row = (
            db.query(LiveRuntimeState)
            .filter(LiveRuntimeState.session_id == session_id)
            .order_by(LiveRuntimeState.updated_at.desc(), LiveRuntimeState.runtime_version.desc())
            .first()
        )
        if row is not None or not live_store_configured():
            return (row.phase if row else None, row.active_tool if row else None)
    finally:
        db.close()

    database_path, _socket_path = catalogd_paths()
    engine = create_catalog_engine(database_path)
    try:
        with SqlSession(engine) as db:
            row = (
                db.query(LiveRuntimeState)
                .filter(LiveRuntimeState.session_id == session_id)
                .order_by(LiveRuntimeState.updated_at.desc(), LiveRuntimeState.runtime_version.desc())
                .first()
            )
            return (row.phase if row else None, row.active_tool if row else None)
    finally:
        engine.dispose()


def test_stale_presence_does_not_overwrite_newer_signal(tmp_path):
    """Older thinking after a newer blocked signal must not overwrite the runtime state."""
    factory = _make_db(tmp_path, "stale_presence.db")
    sid = _seed(factory)
    now = datetime.now(timezone.utc)

    client = _client(factory)
    try:
        blocked = client.post(
            "/agents/presence",
            json={
                "session_id": sid,
                "state": "blocked",
                "tool_name": "Bash",
                "provider": "claude",
                "occurred_at": now.isoformat(),
                "dedupe_key": "blocked-new",
            },
            headers={"X-Device-Token": "dev"},
        )
        assert blocked.status_code == 204

        thinking = client.post(
            "/agents/presence",
            json={
                "session_id": sid,
                "state": "thinking",
                "provider": "claude",
                "occurred_at": (now - timedelta(seconds=30)).isoformat(),
                "dedupe_key": "thinking-old",
            },
            headers={"X-Device-Token": "dev"},
        )
        assert thinking.status_code == 204

        assert _get_presence_row(factory, sid) == ("blocked", "Bash")
    finally:
        from zerg.main import api_app

        api_app.dependency_overrides.clear()


def test_presence_invalid_state_is_noop(tmp_path):
    """Truly unknown presence states are ignored (no DB write, no state transitions)."""
    factory = _make_db(tmp_path, "invalid_presence_state.db")
    sid = _seed(factory)

    client = _client(factory)
    try:
        resp = client.post(
            "/agents/presence",
            json={"session_id": sid, "state": "totally_unknown_state", "tool_name": "bash", "provider": "claude"},
            headers={"X-Device-Token": "dev"},
        )
        assert resp.status_code == 204
        assert _get_presence_row(factory, sid) == (None, None)
    finally:
        from zerg.main import api_app

        api_app.dependency_overrides.clear()


def test_presence_non_running_state_clears_tool_name(tmp_path):
    """tool_name is cleared whenever state transitions away from running."""
    factory = _make_db(tmp_path, "presence_tool_name_clear.db")
    sid = _seed(factory)

    client = _client(factory)
    try:
        running = client.post(
            "/agents/presence",
            json={"session_id": sid, "state": "running", "tool_name": "bash", "provider": "claude"},
            headers={"X-Device-Token": "dev"},
        )
        assert running.status_code == 204
        assert _get_presence_row(factory, sid) == ("running", "bash")

        thinking = client.post(
            "/agents/presence",
            json={"session_id": sid, "state": "thinking", "tool_name": "read", "provider": "claude"},
            headers={"X-Device-Token": "dev"},
        )
        assert thinking.status_code == 204
        assert _get_presence_row(factory, sid) == ("thinking", None)
    finally:
        from zerg.main import api_app

        api_app.dependency_overrides.clear()
