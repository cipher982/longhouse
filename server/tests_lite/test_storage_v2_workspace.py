import os
from datetime import UTC
from datetime import datetime
from types import SimpleNamespace
from uuid import uuid4

import pytest
from sqlalchemy.orm import Session

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

import zerg.routers.session_chat as session_chat_module
import zerg.services.console_turns as console_turns_module
import zerg.services.storage_v2_workspace as workspace_module
from zerg.auth.media_url_tokens import MEDIA_URL_TOKEN_PARAMETER
from zerg.auth.media_url_tokens import parse_media_url_token
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveUser
from zerg.routers.agents_storage_v2 import _claude_abandoned_event_ids
from zerg.services.catalog_read_gateway import CatalogReadError
from zerg.services.live_control_catalog import load_live_control_session_snapshot
from zerg.storage_v2.render_objects import RenderRecord


def _media_url_owner(url: str | None, *, sha256: str) -> int | None:
    """The owner a served media URL authorizes for this exact blob."""
    if not url:
        return None
    _, _, query = url.partition("?")
    prefix = f"{MEDIA_URL_TOKEN_PARAMETER}="
    assert query.startswith(prefix), url
    return parse_media_url_token(query[len(prefix) :], sha256=sha256)


class _Catalog:
    async def call(self, method, params, *, timeout_seconds=None):
        assert method == "storage.session.read.v2"
        assert timeout_seconds == 4.25
        return {
            "found": True,
            "commit_seq": "8",
            "session": {"owner_id": "42", "updated_at": "2026-07-12T12:00:00Z"},
        }


@pytest.mark.asyncio
async def test_storage_v2_workspace_composes_catalog_shell_and_tail(monkeypatch):
    session_id = uuid4()
    session = SimpleNamespace(
        provider="codex",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True),
        model_dump=lambda **_kwargs: {"id": str(session_id), "lifecycle": "open", "capabilities": {}},
    )

    async def read_page(**kwargs):
        timing = kwargs.pop("timing")
        assert isinstance(timing, workspace_module.ServerTimingRecorder)
        assert timing.product_surface is None
        assert "catalog_session" in (timing.header_value() or "")
        assert "storage_manifest" in (timing.header_value() or "")
        assert kwargs == {
            "session_id": session_id,
            "owner_id": "42",
            "cursor": None,
            "anchor": "tail",
            "limit": 50,
            "branch_mode": "head",
        }
        return {
            "generation_id": str(uuid4()),
            "events": [
                {
                    "event_id": "event-1",
                    "cursor": "cursor-1",
                    "timestamp": "2026-07-12T12:00:00+00:00",
                    "role": "user",
                    "content_text": "ship it",
                    "tool_name": None,
                    "tool_input_json": None,
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "branch_kind": None,
                },
                {
                    "event_id": "event-2",
                    "cursor": "cursor-2",
                    "timestamp": "2026-07-12T12:00:01+00:00",
                    "role": "assistant",
                    "content_text": None,
                    "tool_name": "exec",
                    "tool_input_json": 'const r = await tools.write_stdin({"session_id": 17, "chars": ""}); text(JSON.stringify(r));',
                    "tool_output_text": None,
                    "tool_call_id": "call-2",
                    "branch_kind": None,
                },
            ],
            "next_cursor": "cursor-1",
            "has_more": True,
            "total": 75,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: _Catalog())
    read_args = {}

    def read_session(_session_id, **kwargs):
        read_args.update(kwargs)
        return session, None, "7"

    monkeypatch.setattr(workspace_module, "read_live_catalog_session", read_session)
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    assert result["projection"]["items"][0]["event"]["id"] == "event-1"
    wait_event = result["projection"]["items"][1]["event"]
    assert wait_event["tool_presentation"]["label"] == "Wait"
    assert wait_event["tool_presentation"]["wrapper_recedes"] is True
    assert result["projection"]["next_cursor"] == "cursor-1"
    assert result["projection"]["page_offset"] == 73
    assert result["workspace_revision"]["latest_event_id"] == "event-2"
    assert read_args == {"owner_id": 42}


@pytest.mark.asyncio
async def test_storage_v2_workspace_completes_cursor_tools_when_helm_run_ended(monkeypatch):
    session_id = uuid4()
    session = SimpleNamespace(
        provider="cursor",
        runtime_display=SimpleNamespace(lifecycle="open"),
        session_state=SimpleNamespace(run=SimpleNamespace(lifecycle="ended")),
        capabilities=SimpleNamespace(live_control_available=False, can_start_turn=False),
        model_dump=lambda **_kwargs: {"id": str(session_id), "provider": "cursor", "capabilities": {}},
    )

    async def read_page(**_kwargs):
        return {
            "generation_id": str(uuid4()),
            "events": [
                {
                    "event_id": "cursor-tool-1",
                    "cursor": "cursor-1",
                    "timestamp": "2026-09-04T12:00:00+00:00",
                    "role": "assistant",
                    "content_text": None,
                    "tool_name": "Shell",
                    "tool_input_json": {"command": "pwd"},
                    "tool_output_text": None,
                    "tool_call_id": None,
                    "branch_kind": None,
                }
            ],
            "next_cursor": None,
            "has_more": False,
            "total": 1,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", lambda *_args, **_kwargs: (session, None, "7"))
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    assert result["projection"]["items"][0]["event"]["tool_call_state"] == "completed"


@pytest.mark.asyncio
async def test_storage_v2_workspace_projects_claude_abandoned_sibling(monkeypatch):
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True),
        model_dump=lambda **_kwargs: {"id": str(session_id), "lifecycle": "open", "capabilities": {}},
    )
    events = [
        {
            "event_id": "abandoned",
            "cursor": "cursor-abandoned",
            "timestamp": "2026-07-12T12:00:00+00:00",
            "role": "user",
            "content_text": "first send",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "branch_kind": "abandoned",
        },
        {
            "event_id": "live",
            "cursor": "cursor-live",
            "timestamp": "2026-07-12T12:00:01+00:00",
            "role": "user",
            "content_text": "resend",
            "tool_name": None,
            "tool_input_json": None,
            "tool_output_text": None,
            "tool_call_id": None,
            "branch_kind": None,
        },
    ]

    async def read_page(**kwargs):
        kwargs.pop("timing")
        assert kwargs["branch_mode"] in {"head", "all"}
        return {
            "generation_id": str(uuid4()),
            "events": events if kwargs["branch_mode"] == "all" else events[1:],
            "next_cursor": None,
            "has_more": False,
            "total": 2 if kwargs["branch_mode"] == "all" else 1,
            "abandoned_events": 1,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: _Catalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", lambda _session_id, **_kwargs: (session, None, "7"))
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    head = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )
    all_events = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="all",
        limit=50,
    )

    assert head["projection"]["abandoned_events"] == 1
    assert head["projection"]["total"] == 1
    assert [item["event"]["content_text"] for item in head["projection"]["items"]] == ["resend"]
    assert all_events["projection"]["abandoned_events"] == 1
    assert [item["event"]["content_text"] for item in all_events["projection"]["items"]] == ["first send", "resend"]
    assert all_events["projection"]["items"][0]["event"]["is_head_branch"] is False
    assert all_events["projection"]["total"] == 2
    assert all_events["projection"]["items"][0]["event"]["in_active_context"] is False
    assert all_events["projection"]["items"][1]["event"]["in_active_context"] is True


def test_claude_abandoned_sibling_selection_keeps_linear_chain_on_head():
    def record(event_id, order_time_us, parent_uuid):
        return RenderRecord(
            event_id=event_id,
            order_time_us=order_time_us,
            source_position=order_time_us,
            event_subordinal=0,
            role="user",
            content_text=event_id,
            parent_uuid=parent_uuid,
        )

    records = [
        ((1, "", "", "", "", 1, 0), record("root", 1, None)),
        ((2, "", "", "", "", 2, 0), record("abandoned", 2, "assistant")),
        ((3, "", "", "", "", 3, 0), record("resend", 3, "assistant")),
        ((4, "", "", "", "", 4, 0), record("followup", 4, "resend")),
    ]

    assert _claude_abandoned_event_ids(records) == {"abandoned"}


@pytest.mark.asyncio
async def test_storage_v2_workspace_returns_none_for_legacy_session(monkeypatch):
    class MissingCatalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert timeout_seconds == 4.25
            return {"found": False, "deleted": False}

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: MissingCatalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", lambda _session_id, **_kwargs: (None, None, "0"))
    assert (
        await workspace_module.build_storage_v2_workspace(
            session_id=uuid4(),
            owner_id=42,
            branch_mode="head",
            limit=50,
        )
        is None
    )


@pytest.mark.asyncio
async def test_storage_v2_workspace_returns_none_for_retired_session(monkeypatch):
    session_id = uuid4()

    class RetiredCatalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.read.v2"
            assert params == {"session_id": str(session_id)}
            assert timeout_seconds == 4.25
            return {
                "found": True,
                "session": {
                    "owner_id": "42",
                    "raw_state": "retired",
                    "render_state": "retired",
                },
            }

    session = SimpleNamespace(
        capabilities=SimpleNamespace(live_control_available=False),
    )
    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: RetiredCatalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", lambda _session_id, **_kwargs: (session, None, "11"))
    monkeypatch.setattr(workspace_module, "resolve_session_alias", lambda *_args, **_kwargs: {"found": False})

    async def unexpected_read(**_kwargs):
        raise AssertionError("retired render objects must not be read")

    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", unexpected_read)
    assert (
        await workspace_module.build_storage_v2_workspace(
            session_id=session_id,
            owner_id=42,
            branch_mode="head",
            limit=50,
        )
        is None
    )


@pytest.mark.asyncio
async def test_storage_v2_workspace_follows_alias_away_from_retired_shadow(monkeypatch):
    shadow_session_id = uuid4()
    helm_session_id = uuid4()
    shadow = SimpleNamespace(capabilities=SimpleNamespace(live_control_available=False))
    helm = SimpleNamespace(
        provider="cursor",
        runtime_display=SimpleNamespace(lifecycle="open"),
        session_state=SimpleNamespace(run=SimpleNamespace(lifecycle="ended")),
        capabilities=SimpleNamespace(live_control_available=False, can_start_turn=False),
        model_dump=lambda **_kwargs: {"id": str(helm_session_id), "provider": "cursor", "capabilities": {}},
    )

    class ReboundCatalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.read.v2"
            assert timeout_seconds == 4.25
            if params["session_id"] == str(shadow_session_id):
                return {
                    "found": True,
                    "session": {"owner_id": "42", "raw_state": "retired", "render_state": "retired"},
                }
            assert params["session_id"] == str(helm_session_id)
            return {
                "found": True,
                "session": {"owner_id": "42", "raw_state": "durable", "render_state": "ready"},
            }

    def read_session(candidate, **_kwargs):
        return (shadow if candidate == shadow_session_id else helm), None, "11"

    async def read_page(**kwargs):
        assert kwargs["session_id"] == helm_session_id
        return {
            "generation_id": str(uuid4()),
            "events": [],
            "next_cursor": None,
            "has_more": False,
            "total": 0,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: ReboundCatalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", read_session)
    monkeypatch.setattr(
        workspace_module,
        "resolve_session_alias",
        lambda provider_session_id, **_kwargs: {
            "found": provider_session_id == str(shadow_session_id),
            "session_id": str(helm_session_id),
        },
    )
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    result = await workspace_module.build_storage_v2_workspace(
        session_id=shadow_session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    assert result["session"]["id"] == str(helm_session_id)
    assert result["projection"]["focus_session_id"] == str(helm_session_id)


@pytest.mark.asyncio
async def test_storage_v2_workspace_maps_catalog_read_outage_to_503(monkeypatch):
    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: _Catalog())

    def unavailable(*_args, **_kwargs):
        raise CatalogReadError("catalog_unavailable", "catalog unavailable")

    monkeypatch.setattr(workspace_module, "read_live_catalog_session", unavailable)
    with pytest.raises(workspace_module.HTTPException) as exc_info:
        await workspace_module.build_storage_v2_workspace(
            session_id=uuid4(),
            owner_id=42,
            branch_mode="head",
            limit=50,
        )
    assert exc_info.value.status_code == 503


@pytest.mark.asyncio
async def test_storage_v2_workspace_keeps_live_control_only_session_openable(monkeypatch):
    session_id = uuid4()

    class MissingCatalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert timeout_seconds == 4.25
            return {"found": False, "deleted": False}

    session = SimpleNamespace(
        capabilities=SimpleNamespace(live_control_available=True),
        model_dump=lambda **_kwargs: {"id": str(session_id), "capabilities": {"live_control_available": True}},
    )
    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: MissingCatalog())
    monkeypatch.setattr(workspace_module, "read_live_catalog_session", lambda _session_id, **_kwargs: (session, None, "11"))

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    assert result["control_only"] is True
    assert result["session"]["id"] == str(session_id)
    assert result["projection"]["items"] == []
    assert result["projection"]["total"] == 0


@pytest.mark.asyncio
async def test_empty_console_session_is_openable_before_archive_outbox_drains(monkeypatch, tmp_path):
    session_id = uuid4()
    thread_id = uuid4()
    engine = create_catalog_engine(tmp_path / "empty-console-read-after-write.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    with Session(engine) as db:
        db.add_all(
            [
                LiveUser(id=1, email="owner@example.com", is_active=True),
                LiveUser(id=42, email="other@example.com", is_active=True),
            ]
        )
        db.commit()
    store.create_console_session(
        data={
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "owner_id": 1,
            "provider": "codex",
            "device_id": "cinder",
            "cwd": "/tmp/longhouse",
            "project": "longhouse",
            "provider_config": {"permission_mode": "bypass"},
            "started_at": datetime.now(UTC),
        }
    )
    # Simulate a Console shell created by the prior release, before creation
    # also persisted the direct LiveSession ownership row. Its durable outbox
    # payload remains the compatibility source of ownership truth.
    with Session(engine) as db:
        db.query(LiveSession).filter(LiveSession.session_id == str(session_id)).delete()
        db.commit()

    class ArchiveProjection:
        ready = False

        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.session.read.v2"
            assert params == {"session_id": str(session_id)}
            assert timeout_seconds == 4.25
            if self.ready:
                return {
                    "found": True,
                    "commit_seq": "2",
                    "session": {"owner_id": "1", "updated_at": datetime.now(UTC).isoformat()},
                }
            return {"found": False, "deleted": False}

    archive = ArchiveProjection()
    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: archive)
    monkeypatch.setattr(
        "zerg.services.live_catalog_timeline.shadow_session_state_snapshot",
        lambda candidate, *, owner_id: store.read_shadow_session_state(session_id=candidate, owner_id=owner_id),
    )
    monkeypatch.setattr(
        "zerg.services.catalog_read_gateway.session_snapshot",
        lambda candidate, *, owner_id=None: store.read_session(session_id=candidate, owner_id=owner_id),
    )
    monkeypatch.setattr(
        "zerg.services.live_catalog_timeline.get_machine_control_channel_registry",
        lambda: SimpleNamespace(
            is_online=lambda **_kwargs: True,
            info=lambda **_kwargs: SimpleNamespace(machine_name="cinder"),
            supports=lambda **_kwargs: True,
        ),
    )

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=1,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    assert result["control_only"] is True
    assert result["session"]["origin_kind"] == "console"
    assert result["session"]["capabilities"]["composer_enabled"] is True, tuple(
        result["session"]["capabilities"].get(key)
        for key in ("control_label", "can_start_turn", "start_turn_blocked_by", "can_send_input", "input_mode")
    )
    assert result["session"]["capabilities"]["can_send_input"] is True
    assert result["session"]["capabilities"]["input_mode"] == "console"
    assert result["projection"]["items"] == []
    assert result["projection"]["total"] == 0

    async def archived_page(**_kwargs):
        return {
            "events": [
                {
                    "event_id": "event-1",
                    "cursor": "cursor-1",
                    "role": "assistant",
                    "content_text": "ready",
                    "timestamp": datetime.now(UTC).isoformat(),
                    "branch_kind": "root",
                }
            ],
            "total": 1,
            "generation_id": "generation-1",
            "next_cursor": None,
            "has_more": False,
        }

    archive.ready = True
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", archived_page)
    converged = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=1,
        branch_mode="head",
        limit=50,
    )
    assert converged is not None
    assert converged["control_only"] is False
    assert converged["session"]["id"] == result["session"]["id"]
    assert converged["session"]["capabilities"] == result["session"]["capabilities"]
    assert len(converged["projection"]["items"]) == 1

    control_session = load_live_control_session_snapshot(session_id, owner_id=1)
    assert control_session is not None
    assert control_session.command_family == "console_turn"

    dispatched = {}

    async def enqueue_console(**kwargs):
        dispatched.update(kwargs)
        return SimpleNamespace(turn_id=uuid4(), state="active", error=None)

    monkeypatch.setattr(session_chat_module, "enqueue_catalog_console_turn", enqueue_console)

    # `auto` on Console tries the running turn first (f0591ed69): a replay
    # lookup, then the steer target. Neither is the archive call stubbed above;
    # with no turn running, the send starts one.
    async def no_prior_receipt(**_kwargs):
        return None

    async def no_running_turn(**_kwargs):
        raise console_turns_module.ConsoleTurnUnavailable("steer_requires_active_turn", "no running turn")

    monkeypatch.setattr(session_chat_module, "load_live_input_receipt_by_client_request", no_prior_receipt)
    monkeypatch.setattr(console_turns_module, "console_steer_target", no_running_turn)
    response = await session_chat_module._create_catalog_session_input_response(
        source_session=control_session,
        owner_id=1,
        body=session_chat_module.SessionInputRequest(text="first message", client_request_id="first-send"),
        db=None,
    )
    assert response.outcome == "sent"
    assert dispatched["session_id"] == session_id
    assert dispatched["message"] == "first message"

    assert (
        await workspace_module.build_storage_v2_workspace(
            session_id=session_id,
            owner_id=42,
            branch_mode="head",
            limit=50,
        )
        is None
    )

    with Session(engine) as db:
        catalog_session = db.get(LiveSessionCatalog, str(session_id))
        catalog_session.closed_at = datetime.now(UTC)
        catalog_session.close_reason = "user_closed"
        db.commit()
    closed = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=1,
        branch_mode="head",
        limit=50,
    )
    assert closed is not None
    assert closed["session"]["capabilities"]["composer_enabled"] is False
    assert closed["session"]["capabilities"]["can_send_input"] is False


class _MediaCatalog:
    """A catalog that answers the session read and nothing else."""

    def __init__(self, media_refs):
        self.calls = 0
        self._media_refs = media_refs

    async def call(self, method, params, *, timeout_seconds=None):
        self.calls += 1
        assert method == "storage.session.read.v2", "media must ride the session read, not its own RPC"
        assert timeout_seconds == 4.25
        assert set(params) == {"session_id"}
        return {
            "found": True,
            "commit_seq": "8",
            "session": {"owner_id": "42", "updated_at": "2026-07-12T12:00:00Z"},
            # The live catalog answers the coalesced read with all three
            # provenance sets; a missing key is what makes the workspace fall
            # back to separate RPCs.
            "provider_facts": [],
            "input_receipts": [],
            "media_refs": self._media_refs,
        }


def _line_event(event_id: str, *, envelope: str, position: int, subordinal: int, role: str) -> dict:
    return {
        "event_id": event_id,
        "cursor": event_id,
        "timestamp": "2026-07-12T12:00:00+00:00",
        "role": role,
        "content_text": event_id,
        "tool_name": "screenshot" if role == "tool" else None,
        "tool_call_id": "call-1" if role == "tool" else None,
        "tool_input_json": None,
        "tool_output_text": None,
        "branch_kind": None,
        "raw_locator": {
            "source_envelope_id": envelope,
            "raw_record_ordinal": 0,
            "source_position": position,
            "event_subordinal": subordinal,
        },
    }


def _media_ref(media_hash: str, *, envelope, ref_key: str, state: str = "present", thumb_hash: str | None = None) -> dict:
    return {
        "media_hash": media_hash,
        "envelope_id": envelope,
        "ref_key": ref_key,
        "media_state": state,
        "mime_type": "image/png",
        "byte_size": 4096,
        "thumb_hash": thumb_hash,
        "width": 2880,
        "height": 1800,
    }


@pytest.mark.asyncio
async def test_workspace_places_media_on_the_event_that_owns_the_line(monkeypatch):
    """An image belongs to the line's first event, in the envelope the ref names.

    A provider source line can carry several events, and two envelopes can carry
    events at the same offset. Only the subordinal-zero event inside the ref's own
    envelope owns the media; a ref whose owner is not on this page, or that the
    legacy backfill never placed on a line, is served to nobody rather than
    guessed onto a row.
    """
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True),
        model_dump=lambda **_kwargs: {"id": str(session_id), "capabilities": {}},
    )
    owner_hash = "a" * 64
    other_envelope_hash = "b" * 64
    orphan_hash = "c" * 64
    legacy_hash = "d" * 64
    first_line_hash = "5" * 64
    catalog = _MediaCatalog(
        [
            _media_ref(
                owner_hash,
                envelope="env-a",
                ref_key=f"inline_data_url:40:{'e' * 64}:0",
                thumb_hash="9" * 64,
            ),
            _media_ref(other_envelope_hash, envelope="env-b", ref_key=f"inline_data_url:40:{'f' * 64}:0"),
            _media_ref(orphan_hash, envelope="env-off-page", ref_key=f"inline_data_url:99:{'0' * 64}:0"),
            _media_ref(legacy_hash, envelope=None, ref_key="legacy-ref:12"),
            # A pasted image on the transcript's very first line is stamped at
            # position zero, which is a real position and not a missing one.
            _media_ref(first_line_hash, envelope="env-a", ref_key=f"inline_data_url:0:{'2' * 64}:0"),
        ]
    )

    async def read_page(**_kwargs):
        return {
            "generation_id": str(uuid4()),
            "events": [
                _line_event("owner", envelope="env-a", position=40, subordinal=0, role="tool"),
                _line_event("sibling", envelope="env-a", position=40, subordinal=1, role="assistant"),
                _line_event("same-offset-other-envelope", envelope="env-b", position=40, subordinal=0, role="user"),
                _line_event("unrelated-line", envelope="env-a", position=41, subordinal=0, role="user"),
                _line_event("first-line", envelope="env-a", position=0, subordinal=0, role="user"),
            ],
            "next_cursor": None,
            "has_more": False,
            "total": 4,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(
        workspace_module,
        "read_live_catalog_session",
        lambda _session_id, **_kwargs: (session, None, "7"),
    )
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    events = {item["event"]["id"]: item["event"] for item in result["projection"]["items"]}
    owner_ref = events["owner"]["media_refs"][0]
    assert {key: owner_ref[key] for key in owner_ref if key not in {"blob_url", "thumb_url"}} == {
        "sha256": owner_hash,
        "media_state": "present",
        "mime_type": "image/png",
        "byte_size": 4096,
        # The row can reserve its layout before the bytes arrive.
        "width": 2880,
        "height": 1800,
        "source_path": None,
        "source_offset": 40,
        "json_pointer": None,
        "original_kind": "inline_data_url",
    }
    # An image renders inside a document, so its URL carries a credential the
    # reader can present without a header -- scoped to this owner and this blob.
    assert _media_url_owner(owner_ref["blob_url"], sha256=owner_hash) == 42
    # A derived preview is an ordinary content-addressed object: same route,
    # and its own credential for its own hash.
    assert _media_url_owner(owner_ref["thumb_url"], sha256="9" * 64) == 42
    assert _media_url_owner(owner_ref["blob_url"], sha256="9" * 64) is None
    assert events["sibling"]["media_refs"] == []
    other_ref = events["same-offset-other-envelope"]["media_refs"][0]
    assert other_ref["sha256"] == other_envelope_hash
    assert other_ref["thumb_url"] is None
    assert other_ref["width"] == 2880
    assert other_ref["height"] == 1800
    assert owner_ref["blob_url"] != other_ref["blob_url"]
    assert _media_url_owner(other_ref["blob_url"], sha256=other_envelope_hash) == 42
    assert events["unrelated-line"]["media_refs"] == []
    assert [ref["sha256"] for ref in events["first-line"]["media_refs"]] == [first_line_hash]
    assert events["first-line"]["media_refs"][0]["source_offset"] == 0
    assert catalog.calls == 1


@pytest.mark.asyncio
async def test_workspace_reports_missing_bytes_as_missing_not_present(monkeypatch):
    """A reference whose object never landed must not claim its bytes are served."""
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True),
        model_dump=lambda **_kwargs: {"id": str(session_id), "capabilities": {}},
    )
    catalog = _MediaCatalog([_media_ref("a" * 64, envelope="env-a", ref_key=f"inline_data_url:40:{'e' * 64}:0", state="missing")])

    async def read_page(**_kwargs):
        return {
            "generation_id": str(uuid4()),
            "events": [_line_event("owner", envelope="env-a", position=40, subordinal=0, role="user")],
            "next_cursor": None,
            "has_more": False,
            "total": 1,
        }

    monkeypatch.setattr(workspace_module, "get_catalogd_client", lambda: catalog)
    monkeypatch.setattr(
        workspace_module,
        "read_live_catalog_session",
        lambda _session_id, **_kwargs: (session, None, "7"),
    )
    monkeypatch.setattr(workspace_module, "read_storage_v2_session_events_page", read_page)

    result = await workspace_module.build_storage_v2_workspace(
        session_id=session_id,
        owner_id=42,
        branch_mode="head",
        limit=50,
    )

    assert result is not None
    refs = result["projection"]["items"][0]["event"]["media_refs"]
    assert [ref["media_state"] for ref in refs] == ["missing"]
