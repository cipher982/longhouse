"""A machine's sleeps reach its sessions' timelines, and a reply cut off by one says so."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import uuid4

import pytest

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.server import CatalogDaemon
from zerg.services.storage_v2_workspace import _workspace_envelope


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-sleeps-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


@pytest.mark.asyncio
async def test_catalogd_keeps_each_sleep_once_and_reads_them_back(daemon_paths):
    database_path, socket_path = daemon_paths
    engine = create_catalog_engine(database_path)
    initialize_catalog_schema(engine)
    engine.dispose()
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    # 2026-12-09 on cinder: asleep, a five-second dark wake, asleep again.
    first = {"slept_at": "2026-12-10T00:24:39.988+00:00", "woke_at": "2026-12-10T00:31:44.776+00:00"}
    second = {"slept_at": "2026-12-10T00:31:49.775+00:00", "woke_at": "2026-12-10T00:35:25.148+00:00"}
    try:
        recorded = await client.call(
            "machine.sleeps.record.v2",
            {"owner_id": 7, "device_id": "cinder", "sleeps": [first, second], "received_at": "2026-12-10T00:35:30+00:00"},
        )
        assert recorded["recorded"] == 2
        # The engine retries until it hears back; a repeat records nothing new.
        again = await client.call(
            "machine.sleeps.record.v2",
            {"owner_id": 7, "device_id": "cinder", "sleeps": [second], "received_at": "2026-12-10T00:36:30+00:00"},
        )
        assert again["recorded"] == 0
        read = await client.call(
            "machine.sleeps.read.v2",
            {"owner_id": 7, "device_id": "cinder", "since": "2026-12-09T17:50:00+00:00", "limit": 50},
        )
        assert [datetime.fromisoformat(s["slept_at"]) for s in read["sleeps"]] == [
            datetime.fromisoformat(first["slept_at"]),
            datetime.fromisoformat(second["slept_at"]),
        ]
        other = await client.call(
            "machine.sleeps.read.v2", {"owner_id": 7, "device_id": "wisp", "since": "2026-12-09T00:00:00+00:00", "limit": 50}
        )
        assert other["sleeps"] == []
        with pytest.raises(CatalogRemoteError):
            await client.call(
                "machine.sleeps.record.v2",
                {
                    "owner_id": 7,
                    "device_id": "cinder",
                    "sleeps": [{"slept_at": second["woke_at"], "woke_at": second["slept_at"]}],
                    "received_at": "2026-12-10T00:36:30+00:00",
                },
            )
    finally:
        await client.close()
        await daemon.close()


def _event(event_id: str, role: str, at: datetime, text: str, pos: int) -> dict:
    return {
        "event_id": event_id,
        "cursor": event_id,
        "role": role,
        "content_text": text,
        "timestamp": at.isoformat(),
        "raw_locator": {"source_position": pos, "event_subordinal": 0},
    }


def _envelope(events, facts, sleeps):
    session_id = uuid4()
    session = SimpleNamespace(
        provider="codex",
        origin_kind=None,
        device_id="cinder",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    last = events[-1]["timestamp"]
    return _workspace_envelope(
        owner_id=7,
        session_id=session_id,
        session=session,
        session_commit_seq="5",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "5", "session": {"updated_at": last}},
        page={"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None},
        receipts=[],
        facts=facts,
        machine_sleeps=sleeps,
    )


def test_an_error_inside_a_sleep_is_a_cut_off_and_the_sleep_has_its_row():
    t0 = datetime(2026, 12, 10, 0, 24, 26, tzinfo=UTC)
    slept, woke = datetime(2026, 12, 10, 0, 24, 40, tzinfo=UTC), datetime(2026, 12, 10, 0, 35, 25, tzinfo=UTC)
    failed = woke + timedelta(seconds=20)
    events = [_event("a-1", "assistant", t0, "Checking the canary.", 0)]
    facts = [
        {
            "kind": "step.api_error",
            "at": failed,
            "source_position": 1,
            # A provider whose own words blame the network, not sleep.
            "payload": {"error": "stream disconnected before completion", "terminal": True},
        }
    ]
    items = _envelope(events, facts, [(slept, woke)])["projection"]["items"]
    by_kind = {item["event"]["id"]: item["event"] for item in items}
    sleep_rows = [event for event in by_kind.values() if event.get("machine_sleep")]
    assert len(sleep_rows) == 1
    assert sleep_rows[0]["machine_sleep"]["machine"] == "cinder"
    assert sleep_rows[0]["content_text"] == "cinder was asleep for 11 min"
    notice = next(event for event in by_kind.values() if event.get("api_error"))
    assert notice["api_error"]["failure_class"] == "machine_slept"
    assert notice["api_error"]["headline"] == "Cut off: cinder went to sleep"
    order = [item["event"]["id"] for item in items]
    assert order.index("a-1") < order.index(sleep_rows[0]["id"]) < order.index(notice["id"])


def test_a_sleep_long_after_the_last_work_is_not_shown_and_errors_outside_sleep_keep_their_class():
    t0 = datetime(2026, 12, 10, 0, 0, tzinfo=UTC)
    events = [_event("a-1", "assistant", t0, "Done.", 0)]
    facts = [
        {
            "kind": "step.api_error",
            "at": t0 + timedelta(minutes=1),
            "source_position": 1,
            "payload": {"error": "stream disconnected before completion", "terminal": True},
        }
    ]
    night = (t0 + timedelta(hours=3), t0 + timedelta(hours=10))
    items = _envelope(events, facts, [night])["projection"]["items"]
    assert not [item for item in items if item["event"].get("machine_sleep")]
    notice = next(item["event"] for item in items if item["event"].get("api_error"))
    assert notice["api_error"]["failure_class"] == "network"


def test_the_header_and_a_console_receipt_agree_with_the_timeline_about_a_sleep(tmp_path):
    from sqlalchemy import insert

    from zerg.catalogd.store_mixins._session_facts import _sleeps_covering_newest_error
    from zerg.models.live_store import LiveMachineSleep
    from zerg.services.session_state_facts_projector import project_provider_failure
    from zerg.services.storage_v2_workspace import _failed_turn_notice

    slept, woke = datetime(2026, 12, 10, 0, 24, 40, tzinfo=UTC), datetime(2026, 12, 10, 0, 35, 25, tzinfo=UTC)
    engine = create_catalog_engine(tmp_path / "live.db")
    initialize_catalog_schema(engine)
    with engine.begin() as connection:
        connection.execute(
            insert(LiveMachineSleep.__table__).values(owner_id=7, device_id="cinder", slept_at=slept, woke_at=woke, received_at=woke)
        )
    error = {"kind": "step.api_error", "at": (woke + timedelta(seconds=20)).isoformat(), "source_position": 4, "payload": {}}
    with engine.connect() as connection:
        covered = _sleeps_covering_newest_error(
            connection,
            catalogs={"s-1": {"device_id": "cinder"}, "s-2": {"device_id": "wisp"}},
            provider_facts_by_session={"s-1": [error], "s-2": [error]},
        )
    engine.dispose()
    assert set(covered) == {"s-1"}

    facts = [{**error, "payload": {"error": "stream disconnected before completion", "terminal": True}}]
    header = project_provider_failure(facts, turn_started_at=None, last_user_input_at=None, slept=True)
    assert header is not None and header.failure_class == "machine_slept"
    assert project_provider_failure(facts, turn_started_at=None, last_user_input_at=None).failure_class == "network"

    receipt = {
        "turn_state": "failed",
        "provider": "codex",
        "created_at": (slept - timedelta(seconds=30)).isoformat(),
        "updated_at": (woke + timedelta(seconds=5)).isoformat(),
        "error_json": '{"code": "provider_unreachable", "message": "stream disconnected before completion"}',
    }
    _sent, _failed, payload, _text = _failed_turn_notice(receipt, machine="cinder", sleeps=[(slept, woke)])
    assert payload["failure_class"] == "machine_slept"
    assert payload["headline"] == "Cut off: cinder went to sleep"
    _sent, _failed, payload, _text = _failed_turn_notice(receipt, machine="cinder", sleeps=[])
    assert payload["failure_class"] == "network"


def test_an_overnight_sleep_reads_in_hours():
    from zerg.services.storage_v2_workspace import _sleep_item

    slept = datetime(2026, 12, 10, 4, 0, tzinfo=UTC)
    item = _sleep_item(session_id=uuid4(), slept_at=slept, woke_at=slept + timedelta(hours=8, minutes=5), machine="cinder")
    assert item["event"]["content_text"] == "cinder was asleep for 8 h 5 min"


def test_a_sleep_explains_a_vague_failure_but_never_hides_a_clear_one():
    from zerg.services.provider_failure import describe_failure

    vague = describe_failure("stream disconnected before completion", slept=True, provider="claude", machine="cinder")
    assert vague["failure_class"] == "machine_slept"
    assert vague["code"] == "machine_slept"
    # A usage limit hit just before the lid closed is still a usage limit.
    quota = describe_failure("You've hit your usage limit", slept=True, provider="claude", machine="cinder")
    assert quota["failure_class"] == "quota"
    auth = describe_failure("Invalid API key", status_code=401, slept=True, provider="claude", machine="cinder")
    assert auth["failure_class"] == "auth"


def test_a_cut_off_says_when_the_reply_was_cut_not_when_the_error_was_written():
    t0 = datetime(2026, 12, 10, 0, 24, 26, tzinfo=UTC)
    slept, woke = datetime(2026, 12, 10, 0, 24, 40, tzinfo=UTC), datetime(2026, 12, 10, 0, 35, 25, tzinfo=UTC)
    events = [_event("a-1", "assistant", t0, "Checking the canary.", 0)]
    facts = [
        {
            "kind": "step.api_error",
            "at": woke + timedelta(seconds=20),
            "source_position": 1,
            "payload": {"error": "stream disconnected before completion", "terminal": True},
        }
    ]
    items = _envelope(events, facts, [(slept, woke)])["projection"]["items"]
    notice = next(item["event"] for item in items if item["event"].get("api_error"))
    assert notice["api_error"]["code"] == "machine_slept"
    assert datetime.fromisoformat(notice["api_error"]["cut_off_at"]) == slept


def test_a_page_that_starts_after_the_sleep_still_shows_it():
    # The previous page ended with the work before the sleep; this one opens
    # with what the provider wrote as the machine woke.
    slept, woke = datetime(2026, 12, 10, 0, 24, 40, tzinfo=UTC), datetime(2026, 12, 10, 0, 35, 25, tzinfo=UTC)
    events = [
        _event("a-2", "assistant", woke + timedelta(seconds=20), "API Error: stream disconnected", 5),
        _event("a-3", "assistant", woke + timedelta(minutes=5), "Back.", 6),
    ]
    facts = [{"kind": "step.tool_call", "at": slept - timedelta(minutes=2), "source_position": 3, "payload": {}}]
    items = _envelope(events, facts, [(slept, woke)])["projection"]["items"]
    assert [item for item in items if item["event"].get("machine_sleep")]
    # A page that opens long after the wake does not repeat it.
    later = [_event("a-9", "assistant", woke + timedelta(hours=1), "Later.", 9)]
    items = _envelope(later, facts, [(slept, woke)])["projection"]["items"]
    assert not [item for item in items if item["event"].get("machine_sleep")]


@pytest.mark.asyncio
async def test_the_projection_route_shows_the_same_sleep_as_the_workspace(monkeypatch):
    from zerg.services import storage_v2_workspace as workspace

    t0 = datetime(2026, 12, 10, 0, 24, 26, tzinfo=UTC)
    slept, woke = datetime(2026, 12, 10, 0, 24, 40, tzinfo=UTC), datetime(2026, 12, 10, 0, 35, 25, tzinfo=UTC)
    events = [_event("a-1", "assistant", t0, "Checking the canary.", 0)]
    facts = [
        {
            "kind": "step.api_error",
            "at": woke + timedelta(seconds=20),
            "source_position": 1,
            "payload": {"error": "stream disconnected before completion", "terminal": True},
        }
    ]
    expected = _envelope(events, facts, [(slept, woke)])["projection"]["items"]
    session_id = uuid4()
    session = SimpleNamespace(
        provider="codex",
        origin_kind=None,
        device_id="cinder",
        started_at=t0,
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    storage = {"commit_seq": "5", "session": {"updated_at": events[-1]["timestamp"]}}

    async def resolve(*_args, **_kwargs):
        return session_id, session, "5", storage, {}

    async def page(**_kwargs):
        return {"events": events, "total": len(events), "generation_id": "g1", "next_cursor": None}

    async def provenance(*_args):
        return [], facts

    async def sleeps(_catalogd, *, owner_id, device_id, since):
        assert (owner_id, device_id) == (7, "cinder")
        return [(slept, woke)]

    monkeypatch.setattr(workspace, "_catalogd_or_unavailable", lambda: object())
    monkeypatch.setattr(workspace, "_resolve_storage_v2_session", resolve)
    monkeypatch.setattr(workspace, "_continuation_path_info", lambda *_args: ([session_id], None))
    monkeypatch.setattr(workspace, "read_storage_v2_session_events_page", page)
    monkeypatch.setattr(workspace, "_session_provenance", provenance)
    monkeypatch.setattr(workspace, "_machine_sleeps", sleeps)
    projection = await workspace.build_storage_v2_projection(session_id=session_id, owner_id=7, branch_mode="head", limit=50)
    assert projection is not None

    def shape(items):
        return [
            (item["event"].get("machine_sleep") is not None, (item["event"].get("api_error") or {}).get("failure_class")) for item in items
        ]

    assert shape(projection["items"]) == shape(expected)
    assert any(sleep_row for sleep_row, _ in shape(expected))
