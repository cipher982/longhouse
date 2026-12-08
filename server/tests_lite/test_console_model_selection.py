from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

pytest_plugins = ("tests_lite.live_catalog_harness",)

from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from zerg.catalogd.store import CatalogStore  # noqa: E402
from zerg.models.live_store import LiveSessionThread  # noqa: E402
from zerg.models.live_store import LiveUser  # noqa: E402
from zerg.services.console_turns import dispatch_catalog_claimed_turn  # noqa: E402
from zerg.services.console_turns import enqueue_catalog_console_turn  # noqa: E402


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


class _StoreCatalog:
    """RPC-shaped facade for the real CatalogStore used by the replay test."""

    def __init__(self, store: CatalogStore) -> None:
        self.store = store

    async def call(self, method: str, params: dict[str, object], **_kwargs: object) -> dict[str, object]:
        if method == "session.console.turn.enqueue.v2":
            data = dict(params["turn"])
            data["created_at"] = datetime.fromisoformat(str(data["created_at"]))
            return self.store.enqueue_console_turn(data=data)
        if method == "session.console.turn.current.v2":
            return self.store.read_current_console_turn(
                session_id=str(params["session_id"]),
                owner_id=int(params["owner_id"]),
            )
        if method == "session.console.turn.update.v2":
            data = dict(params["turn"])
            data["updated_at"] = datetime.fromisoformat(str(data["updated_at"]))
            return self.store.update_console_turn(data=data)
        raise AssertionError(f"unexpected RPC: {method}")


def _store(tmp_path, *, model: str | None = "model-B") -> tuple[object, CatalogStore, str, str]:
    engine = create_catalog_engine(tmp_path / "console-models.db")
    initialize_catalog_schema(engine)
    with Session(engine) as db:
        db.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        db.commit()
    session_id = str(uuid4())
    thread_id = str(uuid4())
    provider_config = {"permission_mode": "bypass"}
    if model is not None:
        provider_config["model"] = model
    CatalogStore(engine).create_console_session(
        data={
            "session_id": session_id,
            "thread_id": thread_id,
            "owner_id": 1,
            "provider": "codex",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": provider_config,
            "started_at": datetime.now(UTC),
        }
    )
    return engine, CatalogStore(engine), session_id, thread_id


def _enqueue(
    store: CatalogStore,
    *,
    session_id: str,
    message: str,
    client_request_id: str,
    model: object = ...,
) -> dict[str, object]:
    data: dict[str, object] = {
        "session_id": session_id,
        "owner_id": 1,
        "message": message,
        "client_request_id": client_request_id,
        "created_at": datetime.now(UTC),
    }
    if model is not ...:
        data["model"] = model
    return store.enqueue_console_turn(data=data)


@pytest.mark.asyncio
async def test_enqueued_model_is_frozen_in_dispatched_machine_payload(tmp_path):
    engine, store, session_id, thread_id = _store(tmp_path)
    try:
        _enqueue(store, session_id=session_id, message="first", client_request_id="frozen", model="model-A")
        with Session(engine) as db:
            thread = db.get(LiveSessionThread, thread_id)
            assert thread is not None
            thread.provider_config_json = json.dumps({"permission_mode": "bypass", "model": "model-B"})
            db.commit()

        current = store.read_current_console_turn(session_id=session_id, owner_id=1)
        assert current["turn"]["provider_config"]["model"] == "model-A"
        registry = _Registry()
        await dispatch_catalog_claimed_turn(
            owner_id=1,
            turn=current["turn"],
            client=_UpdateCatalog(current["turn"]),
            registry=registry,
        )
        assert registry.commands[0]["payload"]["model"] == "model-A"
    finally:
        engine.dispose()


@pytest.mark.asyncio
async def test_recovered_starting_turn_replay_uses_turn_model(tmp_path, monkeypatch):
    engine, store, session_id, thread_id = _store(tmp_path)
    try:
        first = _enqueue(store, session_id=session_id, message="first", client_request_id="replay-first", model="model-A")
        second = _enqueue(store, session_id=session_id, message="second", client_request_id="replay-second")
        assert first["turn"]["state"] == "starting"
        assert second["turn"]["state"] == "queued"
        with Session(engine) as db:
            thread = db.get(LiveSessionThread, thread_id)
            assert thread is not None
            thread.provider_config_json = json.dumps({"permission_mode": "bypass", "model": "model-B"})
            db.commit()
        from zerg.services import catalogd_supervisor

        monkeypatch.setattr(catalogd_supervisor, "get_catalogd_client", lambda: _StoreCatalog(store))
        registry = _Registry()
        replayed = await enqueue_catalog_console_turn(
            owner_id=1,
            session_id=UUID(session_id),
            message="third",
            client_request_id="replay-third",
            registry=registry,
        )
        assert replayed.state == "queued"
        assert registry.commands[0]["payload"]["model"] == "model-A"
    finally:
        engine.dispose()


@pytest.mark.asyncio
async def test_model_key_presence_controls_inheritance_and_dispatch_payload(tmp_path):
    engine, store, inherited_session_id, _thread_id = _store(tmp_path)
    try:
        inherited = _enqueue(
            store,
            session_id=inherited_session_id,
            message="inherits",
            client_request_id="inherits",
        )
        assert inherited["turn"]["provider_config"]["model"] == "model-B"

        explicit_none_session_id = str(uuid4())
        explicit_none_thread_id = str(uuid4())
        store.create_console_session(
            data={
                "session_id": explicit_none_session_id,
                "thread_id": explicit_none_thread_id,
                "owner_id": 1,
                "provider": "codex",
                "device_id": "cinder",
                "cwd": "/tmp/longhouse",
                "provider_config": {"permission_mode": "bypass", "model": "model-B"},
                "started_at": datetime.now(UTC),
            }
        )
        explicit_none = _enqueue(
            store,
            session_id=explicit_none_session_id,
            message="clears",
            client_request_id="clears",
            model=None,
        )
        assert "model" not in explicit_none["turn"]["provider_config"]
        registry = _Registry()
        await dispatch_catalog_claimed_turn(
            owner_id=1,
            turn=explicit_none["turn"],
            client=_UpdateCatalog(explicit_none["turn"]),
            registry=registry,
        )
        assert "model" not in registry.commands[0]["payload"]
    finally:
        engine.dispose()


def test_console_turn_idempotency_includes_model(tmp_path):
    engine, store, session_id, _thread_id = _store(tmp_path)
    try:
        first = _enqueue(store, session_id=session_id, message="same", client_request_id="same-id", model="model-A")
        replay = _enqueue(store, session_id=session_id, message="same", client_request_id="same-id", model="model-A")
        conflict = _enqueue(store, session_id=session_id, message="same", client_request_id="same-id", model="model-C")
        assert first["created"] is True
        assert replay["created"] is False
        assert replay["idempotency_conflict"] is False
        assert replay["turn"] == first["turn"]
        assert conflict["idempotency_conflict"] is True
    finally:
        engine.dispose()


def test_console_create_model_and_blank_model_are_served_on_session_detail(live_catalog, monkeypatch):
    from zerg.dependencies.browser_route_auth import get_current_browser_route_caller
    from zerg.routers import session_chat

    owner_id = live_catalog.create_user("model-detail@example.test")
    cookie = live_catalog.browser_cookie(owner_id=owner_id, email="model-detail@example.test")

    class Registry:
        @staticmethod
        def supports(**_kwargs: object) -> bool:
            return True

        @staticmethod
        def provider_readiness_state(**_kwargs: object) -> None:
            return None

    monkeypatch.setattr(session_chat, "get_machine_control_channel_registry", lambda: Registry())
    with live_catalog.http_client(extra_overrides={get_current_browser_route_caller: lambda: SimpleNamespace(id=owner_id)}) as client:
        created = client.post(
            "/sessions/console",
            json={"provider": "codex", "device_id": "cinder", "cwd": "/tmp/model-detail", "model": "model-A"},
            cookies={"longhouse_session": cookie},
        )
        assert created.status_code == 201, created.text
        created_session_id = created.json()["session_id"]
        detail = client.get(
            f"/timeline/sessions/{created_session_id}",
            cookies={"longhouse_session": cookie},
        )
        assert detail.status_code == 200, detail.text
        assert detail.json()["selected_model"] == "model-A"

        blank = client.post(
            "/sessions/console",
            json={"provider": "codex", "device_id": "cinder", "cwd": "/tmp/model-detail", "model": "   "},
            cookies={"longhouse_session": cookie},
        )
        assert blank.status_code == 201, blank.text
        blank_session_id = blank.json()["session_id"]
        blank_detail = client.get(
            f"/timeline/sessions/{blank_session_id}",
            cookies={"longhouse_session": cookie},
        )
        assert blank_detail.status_code == 200, blank_detail.text


def _create_recent_session(live_catalog, *, owner_id: int, model: str | None, launch_actor: str = "user") -> str:
    session_id = str(uuid4())
    thread_id = str(uuid4())
    provider_config = {"permission_mode": "bypass"}
    if model is not None:
        provider_config["model"] = model
    result = live_catalog.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": session_id,
                "thread_id": thread_id,
                "owner_id": owner_id,
                "provider": "codex",
                "device_id": "cinder",
                "cwd": "/tmp/recent-models",
                "project": "recent-models",
                "launch_actor": launch_actor,
                "provider_config": provider_config,
                "started_at": datetime.now(UTC).isoformat(),
            }
        },
    )
    assert result["created"] is True
    return session_id


def _insert_usage(live_catalog, *, session_id: str, source_epoch: str, model: str, position: int, at: datetime) -> None:
    result = live_catalog.rpc(
        "session.provider_facts.insert.v2",
        {
            "session_id": session_id,
            "source_epoch": source_epoch,
            "provider_facts": [
                {
                    "kind": "step.usage",
                    "at": at.isoformat(),
                    "source_position": position,
                    "payload": {"model": model, "output_tokens": 1},
                }
            ],
        },
    )
    assert result["inserted"] == 1


def test_recent_models_dedupes_orders_and_serves_both_machine_routes(live_catalog):
    owner_id = live_catalog.create_user("recent-models@example.test")
    token = live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    older = datetime.now(UTC) - timedelta(minutes=3)
    duplicate = _create_recent_session(live_catalog, owner_id=owner_id, model=None)
    newest = _create_recent_session(live_catalog, owner_id=owner_id, model=None)
    excluded = _create_recent_session(live_catalog, owner_id=owner_id, model=None, launch_actor="automation")
    no_usage = _create_recent_session(live_catalog, owner_id=owner_id, model=None)
    _insert_usage(live_catalog, session_id=duplicate, source_epoch=str(uuid4()), model="Model-A", position=1, at=older)
    _insert_usage(live_catalog, session_id=newest, source_epoch=str(uuid4()), model="model-a", position=1, at=older + timedelta(minutes=2))
    _insert_usage(live_catalog, session_id=newest, source_epoch=str(uuid4()), model="Model-B", position=2, at=older + timedelta(minutes=1))
    _insert_usage(live_catalog, session_id=excluded, source_epoch=str(uuid4()), model="Hidden", position=1, at=older + timedelta(minutes=4))
    _insert_usage(
        live_catalog, session_id=newest, source_epoch=str(uuid4()), model="<synthetic>", position=3, at=older + timedelta(minutes=5)
    )
    assert no_usage

    direct = live_catalog.rpc(
        "machine.models.list.v2",
        {"owner_id": owner_id, "device_id": "cinder", "provider": "codex", "limit": 12},
    )
    assert [item["model"] for item in direct["models"]] == ["model-a", "Model-B"]
    assert all(item["last_used_at"] for item in direct["models"])

    with live_catalog.http_client() as client:
        agents = client.get(
            "/agents/machines/cinder/providers/codex/models",
            params={"limit": 12},
            headers={"X-Agents-Token": token},
        )
        assert agents.status_code == 200, agents.text
        assert [item["model"] for item in agents.json()["models"]] == ["model-a", "Model-B"]
        browser = client.get(
            "/timeline/machines/cinder/providers/codex/models",
            params={"limit": 12},
            cookies={"longhouse_session": live_catalog.browser_cookie(owner_id=owner_id, email="recent-models@example.test")},
        )
        assert browser.status_code == 200, browser.text
        assert [item["model"] for item in browser.json()["models"]] == ["model-a", "Model-B"]
        # Display names use the session header's naming, so the composer's
        # model chip and usage_latest.label never disagree. No machine is
        # connected here, so every row is history and there is no default.
        for response in (agents, browser):
            body = response.json()
            assert [item["label"] for item in body["models"]] == ["model a", "model b"]
            assert {item["source"] for item in body["models"]} == {"history"}
            assert body["default"] is None


def test_console_launch_models_count_as_history_for_providers_without_usage(live_catalog):
    """Cursor transcripts carry no usage, so a model Longhouse launched with is its only history."""

    owner_id = live_catalog.create_user("launch-history@example.test")
    live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    session_id = str(uuid4())
    created = live_catalog.rpc(
        "session.console.create.v2",
        {
            "session": {
                "session_id": session_id,
                "thread_id": str(uuid4()),
                "owner_id": owner_id,
                "provider": "cursor",
                "device_id": "cinder",
                "cwd": "/tmp/launch-history",
                "project": "launch-history",
                "launch_actor": "user",
                "provider_config": {"model": "kimi-k3"},
                "started_at": datetime.now(UTC).isoformat(),
            }
        },
    )
    assert created["created"] is True
    for index, model in enumerate(["grok-4.7", None, "kimi-k3"]):
        turn = {
            "session_id": session_id,
            "owner_id": owner_id,
            "message": f"turn {index}",
            "client_request_id": f"launch-history-{index}",
            "created_at": (datetime.now(UTC) + timedelta(seconds=index)).isoformat(),
        }
        if model is not None:
            turn["model"] = model
        live_catalog.rpc("session.console.turn.enqueue.v2", {"turn": turn})

    result = live_catalog.rpc(
        "machine.models.list.v2",
        {"owner_id": owner_id, "device_id": "cinder", "provider": "cursor", "limit": 12},
    )
    assert [(row["model"], row["device_id"]) for row in result["models"]] == [("kimi-k3", "cinder"), ("grok-4.7", "cinder")]


class _ReportRegistry:
    """The registry surface machine_model_choices reads: per-machine provider reports."""

    def __init__(self, reports: dict[str, dict[str, object]]) -> None:
        from zerg.services.machine_control_channel import _normalized_provider_models

        self._infos = {
            device_id: SimpleNamespace(device_id=device_id, machine_name=device_id, provider_models=_normalized_provider_models(report))
            for device_id, report in reports.items()
        }

    def provider_models(self, *, owner_id: int, device_id: str, provider: str):
        info = self._infos.get(device_id)
        return info.provider_models.get(provider) if info else None

    def list_for_owner(self, *, owner_id: int):
        return list(self._infos.values())


def _choices(monkeypatch, registry, *, device_id: str, provider: str, history: list[dict[str, object]]):
    from zerg.services import machine_models

    monkeypatch.setattr(machine_models, "machine_model_history", lambda **_kwargs: {"models": history})
    return machine_models.machine_model_choices(registry, owner_id=1, device_id=device_id, provider=provider, limit=12)


def test_machine_list_leads_history_follows_and_default_is_named(monkeypatch):
    registry = _ReportRegistry(
        {
            "cinder": {
                "codex": {
                    "default": {"model": "gpt-5.6-luna", "label": "GPT-5.6-Luna"},
                    "models": [
                        {"model": "gpt-6.2-sol", "label": "GPT-6.2-Sol"},
                        {"model": "gpt-5.6-luna", "label": "GPT-5.6-Luna"},
                    ],
                }
            }
        }
    )
    used = "2026-12-01T00:00:00Z"
    result = _choices(
        monkeypatch,
        registry,
        device_id="cinder",
        provider="codex",
        history=[
            {"model": "GPT-5.6-luna", "last_used_at": used, "device_id": "cinder"},
            {"model": "gpt-5.5", "last_used_at": used, "device_id": "cube-ws"},
        ],
    )
    assert result.default is not None
    assert (result.default.model, result.default.label) == ("gpt-5.6-luna", "GPT-5.6-Luna")
    assert [(row.model, row.label, row.source, row.device_id) for row in result.models] == [
        ("gpt-6.2-sol", "GPT-6.2-Sol", "machine", "cinder"),
        ("gpt-5.6-luna", "GPT-5.6-Luna", "machine", "cinder"),
        ("gpt-5.5", "gpt 5.5", "history", "cube-ws"),
    ]
    assert result.models[0].last_used_at is None
    assert result.models[1].last_used_at is not None


def test_a_machine_without_a_list_borrows_one_but_never_another_machines_default(monkeypatch):
    registry = _ReportRegistry(
        {
            "cube-ws": {"cursor": {"default": {"model": "grok-4.7"}, "models": [{"model": "grok-4.7"}]}},
            "cinder": {
                "cursor": {
                    "default": {"model": "kimi-k3", "label": "Kimi K3 Max"},
                    "models": [{"model": "kimi-k3", "label": "Kimi K3 Max"}],
                }
            },
            "wisp": {"antigravity": {"default": {"label": "Gemini 4 Neon (High)"}}},
        }
    )
    borrowed = _choices(monkeypatch, registry, device_id="wisp", provider="cursor", history=[])
    assert borrowed.default is None
    assert [(row.model, row.device_id) for row in borrowed.models] == [("kimi-k3", "cinder")]

    label_only = _choices(monkeypatch, registry, device_id="wisp", provider="antigravity", history=[])
    assert label_only.default is not None
    assert (label_only.default.model, label_only.default.label) == (None, "Gemini 4 Neon (High)")
    assert label_only.models == []

    nothing = _choices(monkeypatch, registry, device_id="unknown-box", provider="pi", history=[])
    assert nothing.default is None and nothing.models == []


def test_slow_history_still_serves_the_machines_own_list(monkeypatch):
    """History only ranks the list; a catalog timeout must not blank the picker."""
    from zerg.services import machine_models
    from zerg.services.catalog_read_gateway import CatalogReadError

    def unavailable(**_kwargs):
        raise CatalogReadError("catalog_unavailable", "deadline exceeded")

    registry = _ReportRegistry({"cube-ws": {"claude": {"default": {"model": "opus"}, "models": [{"model": "claude-opus-5-5"}]}}})
    monkeypatch.setattr(machine_models, "machine_model_history", unavailable)
    result = machine_models.machine_model_choices(registry, owner_id=1, device_id="cube-ws", provider="claude", limit=12)
    assert result.default is not None and result.default.model == "opus"
    assert [(row.model, row.source, row.last_used_at) for row in result.models] == [("claude-opus-5-5", "machine", None)]


def test_reported_models_are_normalized_from_an_engine_we_do_not_control():
    from zerg.services.machine_control_channel import _normalized_provider_models

    assert _normalized_provider_models(None) == {}
    assert _normalized_provider_models(
        {
            "codex": {"models": [{"model": " a "}, {"model": "A"}, {"model": ""}, "junk", {"label": "no id"}], "default": {"model": "  "}},
            "empty": {"models": []},
            "bad": "nope",
        }
    ) == {"codex": {"default": None, "models": [{"model": "a", "label": None}]}}


class _SlowStartRegistry(_Registry):
    """A Machine Agent whose engine takes `start_seconds` to answer a turn start.

    It answers like the real control channel does: a command whose wait budget is
    shorter than the engine's start gets a transport timeout, not a result.
    """

    def __init__(self, start_seconds: int) -> None:
        super().__init__()
        self.start_seconds = start_seconds

    async def send_command(self, **kwargs: object) -> SimpleNamespace:
        self.commands.append(kwargs)
        timeout = int(kwargs["timeout_secs"])
        if timeout < self.start_seconds:
            return SimpleNamespace(
                transport_ok=False,
                message={},
                error=f"Machine Agent control command timed out after {timeout} seconds",
            )
        return SimpleNamespace(transport_ok=True, message={"ok": True, "result": {}}, error=None)


class _FailedStartCatalog:
    def __init__(self, turn: dict[str, object]) -> None:
        self.turn = turn
        self.updates: list[dict[str, object]] = []

    async def call(self, method: str, params: dict[str, object], **_kwargs: object) -> dict[str, object]:
        assert method == "session.console.turn.update.v2"
        self.updates.append(dict(params["turn"]))
        state = str(params["turn"].get("state") or "starting")
        return {"found": True, "applied": True, "turn": {**self.turn, "state": state}, "next_turn": None}


@pytest.mark.asyncio
async def test_omp_turn_start_outwaits_a_provider_start_slower_than_ten_seconds(tmp_path):
    # The OMP engine adapter waits up to 20 s for `ready` and 8 s for identity
    # before it answers, so a 12 s start is healthy. A flat 10 s host wait turned
    # it into turn_start_outcome_unknown and an HTTP 502 (terminal-truth run
    # 43126815849, pass 16).
    engine, store, session_id, _thread_id = _store(tmp_path)
    try:
        _enqueue(store, session_id=session_id, message="first", client_request_id="slow-start")
        current = store.read_current_console_turn(session_id=session_id, owner_id=1)
        turn = {**current["turn"], "provider": "omp"}
        registry = _SlowStartRegistry(start_seconds=12)
        catalog = _FailedStartCatalog(turn)
        dispatched = await dispatch_catalog_claimed_turn(
            owner_id=1,
            turn=turn,
            client=catalog,
            registry=registry,
        )
        assert dispatched.error_code is None, dispatched.error
        assert int(registry.commands[0]["timeout_secs"]) >= 38
    finally:
        engine.dispose()


def test_other_providers_keep_the_ten_second_turn_start_wait():
    from zerg.services.console_turns import console_turn_start_reply_timeout_seconds

    assert console_turn_start_reply_timeout_seconds("codex") == 10
    assert console_turn_start_reply_timeout_seconds("claude") == 10


def test_recent_models_borrows_from_other_enrolled_machines_with_local_first(live_catalog):
    owner_id = live_catalog.create_user("cross-machine-models@example.test")
    live_catalog.create_device_token(owner_id=owner_id, device_id="cinder")
    live_catalog.create_device_token(owner_id=owner_id, device_id="cube-ws")
    other_owner_id = live_catalog.create_user("other-owner@example.test")
    live_catalog.create_device_token(owner_id=other_owner_id, device_id="stranger-box")

    now = datetime.now(UTC)

    def _seed_model_session(target_owner: int, dev: str, model: str, at: datetime) -> None:
        sid = str(uuid4())
        result = live_catalog.rpc(
            "session.console.create.v2",
            {
                "session": {
                    "session_id": sid,
                    "thread_id": str(uuid4()),
                    "owner_id": target_owner,
                    "provider": "claude",
                    "device_id": dev,
                    "cwd": "/Users/david/git/zerg",
                    "project": "zerg",
                    "launch_actor": "user",
                    "provider_config": {},
                    "started_at": at.isoformat(),
                }
            },
        )
        assert result["created"] is True
        _insert_usage(live_catalog, session_id=sid, source_epoch=str(uuid4()), model=model, position=1, at=at)

    # cinder ran opus and sonnet; cube-ws only ran haiku (older than 45 days); stranger ran leaked-model
    _seed_model_session(owner_id, "cinder", "claude-opus-5-5", now - timedelta(days=90))
    _seed_model_session(owner_id, "cinder", "claude-sonnet-5-5", now - timedelta(days=120))
    _seed_model_session(owner_id, "cinder", "claude-haiku-5-5", now - timedelta(seconds=30))
    _seed_model_session(owner_id, "cube-ws", "claude-haiku-5-5", now - timedelta(days=60))
    _seed_model_session(other_owner_id, "stranger-box", "claude-leaked-9", now)

    result = live_catalog.rpc(
        "machine.models.list.v2",
        {"owner_id": owner_id, "device_id": "cube-ws", "provider": "claude", "limit": 12},
    )
    assert [(m["model"], m["device_id"]) for m in result["models"]] == [
        ("claude-haiku-5-5", "cube-ws"),
        ("claude-opus-5-5", "cinder"),
        ("claude-sonnet-5-5", "cinder"),
    ]


def test_cross_machine_workspaces_rewrite_to_target_home_or_tilde():
    from zerg.services.workspace_suggestion_projection import WorkspaceSessionFacts
    from zerg.services.workspace_suggestion_projection import rank_human_workspace_candidates

    now = datetime.now(UTC)

    def _fact(device_id: str, cwd: str, git_repo: str | None, minutes_ago: int) -> WorkspaceSessionFacts:
        at = now - timedelta(minutes=minutes_ago)
        return WorkspaceSessionFacts(
            device_id=device_id,
            provider="claude",
            environment="prod",
            project=None,
            cwd=cwd,
            git_repo=git_repo,
            git_branch="main",
            last_activity_at=at,
            started_at=at,
            origin_kind="console",
            hidden_from_default_timeline=False,
            user_hidden_from_timeline=False,
            launch_actor="user",
            is_sidechain=False,
        )

    remote = [
        _fact("cinder", "/Users/david/git/me", "git@github.com:cipher982/me.git", 1),
        _fact("cinder", "/Users/david/git/zerg/longhouse", "https://github.com/cipher982/longhouse.git", 2),
        _fact("cinder", "/tmp/scratch", "https://github.com/cipher982/scratch.git", 3),
    ]

    # Target machine already has one Linux session -> remote unseen repo rewrites to /home/david/...
    local = [_fact("cube-ws", "/home/david/git/me", "https://github.com/cipher982/me", 10)]
    ranked_with_home = rank_human_workspace_candidates(local, device_id="cube-ws", now=now, days_back=45, limit=12, remote_facts=remote)
    assert [(e.path, e.device_id) for e in ranked_with_home] == [
        ("/home/david/git/me", "cube-ws"),
        ("/home/david/git/zerg/longhouse", "cinder"),
    ]

    # Completely fresh target machine -> remote repos rewrite to ~/...
    ranked_fresh = rank_human_workspace_candidates([], device_id="fresh-box", now=now, days_back=45, limit=12, remote_facts=remote)
    assert [(e.path, e.device_id) for e in ranked_fresh] == [
        ("~/git/me", "cinder"),
        ("~/git/zerg/longhouse", "cinder"),
    ]


def test_console_session_create_accepts_tilde_cwd(live_catalog, monkeypatch):
    from zerg.dependencies.browser_route_auth import get_current_browser_route_caller
    from zerg.routers import session_chat

    owner_id = live_catalog.create_user("tilde-cwd@example.test")
    live_catalog.create_device_token(owner_id=owner_id, device_id="cube-ws")
    cookie = live_catalog.browser_cookie(owner_id=owner_id, email="tilde-cwd@example.test")

    class Registry:
        @staticmethod
        def supports(**_kwargs: object) -> bool:
            return True

        @staticmethod
        def provider_readiness_state(**_kwargs: object) -> None:
            return None

    monkeypatch.setattr(session_chat, "get_machine_control_channel_registry", lambda: Registry())
    with live_catalog.http_client(extra_overrides={get_current_browser_route_caller: lambda: SimpleNamespace(id=owner_id)}) as client:
        created = client.post(
            "/sessions/console",
            json={"provider": "claude", "device_id": "cube-ws", "cwd": "~/git/longhouse"},
            cookies={"longhouse_session": cookie},
        )
        assert created.status_code == 201, created.text
        rejected = client.post(
            "/sessions/console",
            json={"provider": "claude", "device_id": "cube-ws", "cwd": "relative/path"},
            cookies={"longhouse_session": cookie},
        )
        assert rejected.status_code == 400, rejected.text
