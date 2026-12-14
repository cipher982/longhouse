"""A storage-only import must keep the same session and native thread through first send."""

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from tempfile import TemporaryDirectory
from types import SimpleNamespace
from uuid import uuid4

import pytest

from tests_lite.live_catalog_harness import RustCatalogDaemon
from zerg.catalogd.client import CatalogClient
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.services import live_catalog_timeline
from zerg.services import live_control_catalog


@pytest.fixture
def short_path():
    # Keep the catalog Unix socket below the platform's path limit under xdist.
    with TemporaryDirectory(dir="/tmp") as root:
        yield Path(root)


@pytest.mark.asyncio
async def test_imported_session_first_console_send(short_path, monkeypatch):
    now = datetime.now(UTC)
    old = (now - timedelta(days=180)).replace(tzinfo=None)
    database = short_path / "catalog.db"
    socket = short_path / "sock"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    native = str(uuid4())
    ids = {key: str(uuid4()) for key in ("ready", "busy", "missing", "file", "child", "duplicate", "twin", "no_folder")}
    duplicate = str(uuid4())
    with engine.begin() as conn:
        conn.exec_driver_sql(
            "INSERT INTO users(id, email, role, is_active, created_at) VALUES (1, 'user@example.com', 'USER', 1, ?)", (old,)
        )
        for key, sid in ids.items():
            thread = {"ready": native, "missing": None, "duplicate": duplicate, "twin": duplicate}.get(key, str(uuid4()))
            conn.exec_driver_sql(
                """INSERT INTO sessions(session_id, tenant_id, owner_id, provider, provider_session_id,
                    machine_id, cwd, started_at, last_activity_at, user_messages, assistant_messages,
                    transcript_revision, anchor_title, commit_seq, created_at, updated_at, is_subagent)
                    VALUES (?, 'local', '1', ?, ?, 'original', ?, ?, ?, 8, 7, 15, 'Old title', 1, ?, ?, ?)""",
                (
                    sid,
                    "omp" if key == "file" else "codex",
                    thread,
                    None if key == "no_folder" else "/workspace",
                    old,
                    old,
                    old,
                    old,
                    int(key == "child"),
                ),
            )
        conn.exec_driver_sql(
            """INSERT INTO live_session_state(session_id, updated_at, activity_kind, activity_valid_until)
                VALUES (?, ?, 'executing', ?)""",
            (ids["busy"], old, (now + timedelta(minutes=1)).replace(tzinfo=None)),
        )
    engine.dispose()
    daemon = RustCatalogDaemon(database_path=database, socket_path=socket)
    await daemon.start()
    client = CatalogClient(socket)
    registry = SimpleNamespace(info=lambda **kwargs: None, supports=lambda **kwargs: True)
    monkeypatch.setattr(live_catalog_timeline, "get_machine_control_channel_registry", lambda: registry)

    def project(snapshot):
        return live_catalog_timeline.project_catalog_session_facts(snapshot["facts"], observed_at=now)

    async def read(key):
        return await client.call("session.read.v2", {"session_id": ids[key], "owner_id": 1})

    async def send(key, text="continue", owner=1, request="app-1"):
        return await client.call(
            "session.console.turn.enqueue.v2",
            {
                "turn": {
                    "session_id": ids[key],
                    "owner_id": owner,
                    "message": text,
                    "client_request_id": request,
                    "created_at": now.isoformat(),
                }
            },
        )

    try:
        original = await read("ready")
        assert original["facts"]["primary_thread"] is None
        assert project(original).session_state.control.actions.start_turn.reason == "machine_offline"
        registry.info = lambda **kwargs: SimpleNamespace(machine_name="original")
        row = project(original)
        assert row.session_state.mode == "shadow"
        assert row.session_state.control.actions.send_input.state == "unavailable"
        assert row.session_state.control.actions.start_turn.state == "available"
        assert row.capabilities.input_mode == "console"
        assert row.capabilities.continuation_escalates_approval
        assert row.capabilities.composer_enabled
        from zerg.services import catalog_read_gateway

        monkeypatch.setattr(catalog_read_gateway, "session_snapshot", lambda *args, **kw: original)
        source = live_control_catalog.load_live_control_session_snapshot(ids["ready"], owner_id=1)
        assert source.command_family == "console_turn"
        registry.supports = lambda **kwargs: False
        assert project(original).session_state.control.actions.start_turn.reason == "adapter_unavailable"
        registry.supports = lambda **kwargs: True
        assert (await send("ready", owner=2))["found"] is False
        for key, reason in {
            "busy": "execution_owner_conflict",
            "duplicate": "native_thread_ambiguous",
            "missing": "native_thread_missing",
            "no_folder": "execution_target_missing",
        }.items():
            assert project(await read(key)).session_state.control.actions.start_turn.reason == reason
            assert (await send(key))["unavailable"] == reason
            assert (await read(key))["facts"]["primary_thread"] is None
        assert (await send("child"))["unavailable"] == "not_console_session"
        file_snapshot = await read("file")
        assert project(file_snapshot).session_state.control.actions.start_turn.state == "available"
        file_turn = (await send("file"))["turn"]
        assert file_turn["resume_provider_thread_id"] == file_snapshot["facts"]["resume"]["provider_session_id"]
        assert file_turn["resume_session_file"] is None
        assert project(await read("file")).session_state.control.actions.start_turn.state == "available"
        accepted = await send("ready")
        turn = accepted["turn"]
        assert turn["session_id"] == ids["ready"]
        assert turn["resume_provider_thread_id"] == native
        assert turn["provider_prompt_prefix"] is None
        assert (turn["device_id"], turn["cwd"]) == ("original", "/workspace")
        assert (await send("ready"))["turn"]["turn_id"] == turn["turn_id"]
        assert (await send("ready", text="different"))["idempotency_conflict"]
        queued = (await send("ready", request="phone-2"))["turn"]
        assert queued["state"] == "queued"
        assert queued["thread_id"] == turn["thread_id"]
        after = await read("ready")
        assert after["facts"]["catalog"]["anchor_title"] == "Old title"
        assert after["facts"]["catalog"]["transcript_revision"] == 15
        assert project(after).session_state.mode == "console"
    finally:
        await client.close()
        await daemon.close()
