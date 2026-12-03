"""Longhouse sets a Console session's reasoning effort and serves it.

Claude Console launches take an explicit effort (default ``high``), stored on
the thread beside the model, carried to every turn the Machine Agent runs, and
served as ``selected_effort`` so the app shows it before the first reply.
"""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

pytest_plugins = ("tests_lite.live_catalog_harness",)

from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from zerg.catalogd.store import CatalogStore  # noqa: E402
from zerg.models.live_store import LiveUser  # noqa: E402
from zerg.services.console_turns import dispatch_catalog_claimed_turn  # noqa: E402
from zerg.services.live_catalog_launch import resolve_console_effort  # noqa: E402


def test_resolve_console_effort_defaults_validates_and_refuses_unsupported_providers():
    assert resolve_console_effort("claude", None) == "high"
    assert resolve_console_effort("claude", "  ") == "high"
    assert resolve_console_effort("claude", "XHigh") == "xhigh"
    with pytest.raises(ValueError):
        resolve_console_effort("claude", "--bogus")
    assert resolve_console_effort("codex", None) is None
    with pytest.raises(ValueError):
        resolve_console_effort("codex", "high")


class _Registry:
    def __init__(self) -> None:
        self.commands: list[dict[str, object]] = []

    def supports(self, **_kwargs: object) -> bool:
        return True

    async def send_command(self, **kwargs: object) -> SimpleNamespace:
        self.commands.append(kwargs)
        return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)


class _UpdateCatalog:
    def __init__(self, turn: dict[str, object]) -> None:
        self.turn = turn

    async def call(self, method: str, _params: dict[str, object], **_kwargs: object) -> dict[str, object]:
        assert method == "session.console.turn.update.v2"
        return {"found": True, "applied": True, "turn": {**self.turn, "state": "active"}, "next_turn": None}


@pytest.mark.asyncio
async def test_thread_effort_reaches_every_dispatched_turn(tmp_path):
    engine = create_catalog_engine(tmp_path / "console-effort.db")
    initialize_catalog_schema(engine)
    try:
        with Session(engine) as db:
            db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
            db.commit()
        store = CatalogStore(engine)
        session_id = str(uuid4())
        store.create_console_session(
            data={
                "session_id": session_id,
                "thread_id": str(uuid4()),
                "owner_id": 1,
                "provider": "claude",
                "device_id": "cube-ws",
                "cwd": "/tmp/longhouse",
                "project": "longhouse",
                "provider_config": {"model": "claude-opus-5-5", "effort": "max"},
                "started_at": datetime.now(UTC),
            }
        )
        for index in range(2):
            store.enqueue_console_turn(
                data={
                    "session_id": session_id,
                    "owner_id": 1,
                    "message": f"turn {index}",
                    "client_request_id": f"effort-{index}",
                    "created_at": datetime.now(UTC),
                }
            )
        current = store.read_current_console_turn(session_id=session_id, owner_id=1)
        registry = _Registry()
        await dispatch_catalog_claimed_turn(
            owner_id=1,
            turn=current["turn"],
            client=_UpdateCatalog(current["turn"]),
            registry=registry,
        )
        assert registry.commands[0]["payload"]["effort"] == "max"
        assert registry.commands[0]["payload"]["model"] == "claude-opus-5-5"
    finally:
        engine.dispose()


def test_console_create_stores_effort_and_serves_it_on_session_detail(live_catalog, monkeypatch):
    from zerg.dependencies.browser_route_auth import get_current_browser_route_caller
    from zerg.routers import session_chat

    owner_id = live_catalog.create_user("effort-detail@example.test")
    cookie = live_catalog.browser_cookie(owner_id=owner_id, email="effort-detail@example.test")

    class Registry:
        @staticmethod
        def supports(**_kwargs: object) -> bool:
            return True

        @staticmethod
        def provider_readiness_state(**_kwargs: object) -> None:
            return None

    monkeypatch.setattr(session_chat, "get_machine_control_channel_registry", lambda: Registry())
    cookies = {"longhouse_session": cookie}
    with live_catalog.http_client(extra_overrides={get_current_browser_route_caller: lambda: SimpleNamespace(id=owner_id)}) as client:

        def create(**extra: object):
            return client.post(
                "/sessions/console",
                json={"device_id": "cinder", "cwd": "/tmp/effort-detail", **extra},
                cookies=cookies,
            )

        def selected_effort(session_id: str) -> str | None:
            detail = client.get(f"/timeline/sessions/{session_id}", cookies=cookies)
            assert detail.status_code == 200, detail.text
            return detail.json()["selected_effort"]

        chosen = create(provider="claude", effort="low")
        assert chosen.status_code == 201, chosen.text
        assert selected_effort(chosen.json()["session_id"]) == "low"

        default = create(provider="claude")
        assert default.status_code == 201, default.text
        assert selected_effort(default.json()["session_id"]) == "high"

        assert create(provider="claude", effort="ludicrous").status_code == 400
        assert create(provider="codex", effort="high").status_code == 400

        codex = create(provider="codex")
        assert codex.status_code == 201, codex.text
        assert selected_effort(codex.json()["session_id"]) is None
