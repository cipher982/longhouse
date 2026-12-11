"""Stitched single-thread cross-device continuation and edge-case hardening tests."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

import pytest
import yaml
from fastapi import HTTPException
from sqlalchemy.orm import Session

from zerg.catalogd.models import SessionTombstone as LiveSessionTombstone
from zerg.catalogd.models import StorageSession
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSession
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias
from zerg.models.live_store import LiveTimelineCard
from zerg.models.live_store import LiveUser
from zerg.services.continuation_native_state import delete_owner_native_state
from zerg.services.continuation_native_state import delete_session_native_state
from zerg.services.continuation_native_state import is_native_state_snapshot_fresh
from zerg.services.continuation_native_state import read_native_state_snapshot
from zerg.services.continuation_native_state import store_native_state_stream
from zerg.services.live_catalog_timeline import project_catalog_session_facts
from zerg.services.live_catalog_timeline import project_catalog_timeline_snapshot
from zerg.services.session_continuation import PROVIDER_CONTINUATION_MODES
from zerg.services.session_continuation import _load_parent_events_for_brief
from zerg.services.storage_v2_workspace import _SegmentContext
from zerg.services.storage_v2_workspace import _stitch_projection_page
from zerg.storage_v2.contracts import RenderDetailCursor
from zerg.storage_v2.contracts import decode_render_detail_cursor_token
from zerg.storage_v2.contracts import render_detail_cursor_token
from zerg.utils.server_timing import ServerTimingRecorder


def _make_store(tmp_path: Path) -> CatalogStore:
    engine = create_catalog_engine(f"sqlite:///{tmp_path / 'stitched.db'}")
    initialize_catalog_schema(engine)
    with Session(bind=engine) as orm:
        orm.add(LiveUser(id=1, email="owner@example.com", is_active=True))
        orm.commit()
    return CatalogStore(engine)


def _seed_root_session(
    store: CatalogStore,
    *,
    provider: str = "antigravity",
    device_id: str = "laptop-a",
    title: str = "Travel points and itinerary",
    first_msg: str = "Plan a multi-city itinerary using points",
    with_thread: bool = True,
) -> dict[str, str]:
    now = datetime.now(UTC)
    sid = str(uuid4())
    native_id = str(uuid4())
    tid = str(uuid4()) if with_thread else None
    with Session(bind=store.engine) as orm:
        orm.add(
            LiveSessionCatalog(
                session_id=sid,
                provider=provider,
                environment="development",
                project="travel",
                device_id=device_id,
                device_name=device_id,
                cwd="/Users/example/travel",
                started_at=now - timedelta(minutes=10),
                last_activity_at=now - timedelta(minutes=5),
                user_messages=2,
                assistant_messages=2,
                tool_calls=1,
                anchor_title=title,
                anchor_title_source="ai",
                summary_title=title,
                first_user_message_preview=first_msg,
                primary_thread_id=tid,
                origin_kind="shadow",
                created_at=now - timedelta(minutes=10),
                updated_at=now - timedelta(minutes=5),
            )
        )
        orm.add(
            LiveSession(
                session_id=sid,
                owner_id="1",
                provider=provider,
                device_id=device_id,
                machine_id=device_id,
                state="idle",
                started_at=now - timedelta(minutes=10),
                last_seen_at=now - timedelta(minutes=5),
                updated_at=now - timedelta(minutes=5),
            )
        )
        orm.add(
            LiveTimelineCard(
                session_id=sid,
                provider=provider,
                environment="development",
                project="travel",
                device_id=device_id,
                cwd="/Users/example/travel",
                started_at=now - timedelta(minutes=10),
                last_activity_at=now - timedelta(minutes=5),
                summary_title=title,
                first_user_message_preview=first_msg,
                user_messages=2,
                assistant_messages=2,
                tool_calls=1,
                transcript_revision=1,
                archive_state="ready",
                archive_lag_records=0,
                origin_kind="shadow",
                derived_state="idle",
                derived_revision="1",
                parser_revision="live-catalog-v1",
                updated_at=now - timedelta(minutes=5),
            )
        )
        orm.add(
            StorageSession(
                session_id=sid,
                tenant_id="default",
                owner_id="1",
                provider=provider,
                provider_session_id=native_id,
                environment="development",
                project="travel",
                machine_id=device_id,
                cwd="/Users/example/travel",
                started_at=now - timedelta(minutes=10),
                last_activity_at=now - timedelta(minutes=5),
                user_messages=2,
                assistant_messages=2,
                tool_calls=1,
                anchor_title=title,
                anchor_title_source="ai",
                summary_title=title,
                first_user_message_preview=first_msg,
                origin_kind="shadow",
                raw_state="ready",
                render_state="ready",
                transcript_revision=1,
                commit_seq=1,
                created_at=now - timedelta(minutes=10),
                updated_at=now - timedelta(minutes=5),
            )
        )
        if with_thread and tid is not None:
            orm.add(
                LiveSessionThread(
                    id=tid,
                    session_id=sid,
                    provider=provider,
                    device_id=device_id,
                    cwd="/Users/example/travel",
                    provider_config_json="{}",
                    branch_kind="root",
                    is_primary=1,
                    created_at=now - timedelta(minutes=10),
                    updated_at=now - timedelta(minutes=5),
                )
            )
            orm.add(
                LiveSessionThreadAlias(
                    thread_id=tid,
                    provider=provider,
                    alias_kind="provider_session_id",
                    alias_value=native_id,
                    first_seen_at=now - timedelta(minutes=10),
                    last_seen_at=now - timedelta(minutes=5),
                )
            )
        orm.commit()
    return {"session_id": sid, "thread_id": tid or "", "provider_session_id": native_id}


def _create_continuation(
    store: CatalogStore,
    *,
    parent_session_id: str,
    target_device_id: str,
    message: str,
    mechanism: str = "native_fork",
    created_at: datetime | None = None,
) -> dict[str, object]:
    now = created_at or datetime.now(UTC)
    return store.create_continuation_session(
        data={
            "parent_session_id": parent_session_id,
            "session_id": str(uuid4()),
            "thread_id": str(uuid4()),
            "owner_id": 1,
            "target_device_id": target_device_id,
            "target_cwd": "~",
            "mechanism": mechanism,
            "provider_prompt_prefix": "<longhouse_continuation_context>moved</longhouse_continuation_context>",
            "message": message,
            "client_request_id": f"req-{uuid4().hex[:8]}",
            "created_at": now,
        }
    )


def test_provider_continuation_modes_cover_all_managed_providers():
    schema_path = Path(__file__).resolve().parents[2] / "schemas" / "managed_providers.yml"
    manifest = yaml.safe_load(schema_path.read_text(encoding="utf-8"))
    declared = {str(entry["provider"]).strip().lower() for entry in manifest["providers"]}
    assert declared == set(PROVIDER_CONTINUATION_MODES.keys())


def test_legacy_parent_with_null_primary_thread_id_continues_cleanly(tmp_path: Path):
    store = _make_store(tmp_path)
    parent = _seed_root_session(store, provider="claude", device_id="laptop-a", with_thread=False)

    created = _create_continuation(
        store,
        parent_session_id=parent["session_id"],
        target_device_id="workstation-b",
        message="Continue from legacy session",
        mechanism="native_fork",
    )
    assert created["found"] is True
    assert created["created"] is True
    assert created["mechanism"] == "native_fork"
    assert created["turn"]["fork_from_provider_thread_id"] == parent["provider_session_id"]

    with Session(bind=store.engine) as orm:
        parent_cat = orm.get(LiveSessionCatalog, parent["session_id"])
        assert parent_cat is not None
        assert parent_cat.primary_thread_id is not None


def test_continuation_inherits_root_title_and_blocks_non_user_overwrites(tmp_path: Path):
    store = _make_store(tmp_path)
    root = _seed_root_session(store, provider="antigravity", device_id="laptop-a", title="Travel points and itinerary")
    child = _create_continuation(
        store,
        parent_session_id=root["session_id"],
        target_device_id="workstation-b",
        message="Recheck flight prices please",
        mechanism="native_fork",
    )
    child_sid = str(child["session_id"])

    # Child immediately inherits root title on creation.
    with Session(bind=store.engine) as orm:
        child_cat = orm.get(LiveSessionCatalog, child_sid)
        assert child_cat is not None
        assert child_cat.anchor_title == "Travel points and itinerary"
        assert child_cat.summary_title == "Travel points and itinerary"
        # Simulate storage ingest creating StorageSession with a drifted AI title (like pre-fix rows).
        now = datetime.now(UTC)
        orm.add(
            StorageSession(
                session_id=child_sid,
                tenant_id="default",
                owner_id="1",
                provider="antigravity",
                environment="development",
                project="travel",
                machine_id="workstation-b",
                cwd="~",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                assistant_messages=1,
                tool_calls=0,
                anchor_title="Recheck flight prices and options",
                anchor_title_source="ai",
                summary_title="Recheck flight prices and options",
                first_user_message_preview="Recheck flight prices please",
                origin_kind="console",
                raw_state="ready",
                render_state="ready",
                transcript_revision=1,
                commit_seq=5,
                created_at=now,
                updated_at=now,
            )
        )
        orm.commit()

    # Non-user AI and provider title writes on continuation children are rejected.
    ai_res = store.complete_storage_title(
        session_id=UUID(child_sid),
        title="Brand new drifting AI title",
        completed_at=datetime.now(UTC),
        source="ai",
    )
    assert ai_res["changed"] is False
    assert ai_res.get("ineligible") is True

    # Read-time projection inherits root's title even when DB holds an older drifted AI title.
    read_res = store.read_session(session_id=child_sid, owner_id=1)
    assert read_res["found"] is True
    projected = project_catalog_session_facts(read_res["facts"], observed_at=datetime.now(UTC), canonical_heads=None)
    assert projected.timeline_title == "Travel points and itinerary"
    assert projected.anchor_title == "Travel points and itinerary"
    assert projected.thread_root_session_id == root["session_id"]
    assert projected.thread_head_session_id == child_sid
    assert projected.thread_continuation_count == 2

    # Explicit user rename IS allowed and takes precedence.
    user_res = store.complete_storage_title(
        session_id=UUID(child_sid),
        title="Renamed by owner",
        completed_at=datetime.now(UTC),
        source="user",
    )
    assert user_res["changed"] is True
    read_after = store.read_session(session_id=child_sid, owner_id=1)
    projected_after = project_catalog_session_facts(read_after["facts"], observed_at=datetime.now(UTC), canonical_heads=None)
    assert projected_after.timeline_title == "Renamed by owner"


def test_turn2_never_reforks_after_completed_or_active_turn1_but_retries_after_failure(tmp_path: Path):
    store = _make_store(tmp_path)
    root = _seed_root_session(store, provider="claude", device_id="laptop-a")
    child = _create_continuation(
        store,
        parent_session_id=root["session_id"],
        target_device_id="workstation-b",
        message="Turn 1",
        mechanism="native_fork",
    )
    child_sid = str(child["session_id"])
    turn1_id = str(child["turn"]["turn_id"])

    # Case 1: Turn 1 completed with late binding (resume_alias still None). Turn 2 must NOT re-fork.
    with Session(bind=store.engine) as orm:
        t1 = orm.get(LiveConsoleTurn, turn1_id)
        assert t1 is not None
        t1.state = "completed"
        orm.commit()

    turn2 = store.enqueue_console_turn(
        data={
            "session_id": child_sid,
            "owner_id": 1,
            "message": "Turn 2 after completed turn 1",
            "client_request_id": "req-t2-after-ok",
            "created_at": datetime.now(UTC),
        }
    )
    assert turn2["found"] is True
    assert turn2["turn"]["fork_from_session_id"] is None
    assert turn2["turn"]["fork_from_provider_thread_id"] is None
    assert turn2["turn"]["provider_prompt_prefix"] is None

    # Case 2: Separate continuation where Turn 1 FAILED before binding; Turn 2 SHOULD carry fork params.
    child_fail = _create_continuation(
        store,
        parent_session_id=root["session_id"],
        target_device_id="workstation-b",
        message="Turn 1 failing",
        mechanism="native_fork",
    )
    child_fail_sid = str(child_fail["session_id"])
    fail_turn1_id = str(child_fail["turn"]["turn_id"])
    with Session(bind=store.engine) as orm:
        tf = orm.get(LiveConsoleTurn, fail_turn1_id)
        assert tf is not None
        tf.state = "failed"
        orm.commit()

    retry_turn2 = store.enqueue_console_turn(
        data={
            "session_id": child_fail_sid,
            "owner_id": 1,
            "message": "Retry turn 2 after failure",
            "client_request_id": "req-t2-after-fail",
            "created_at": datetime.now(UTC),
        }
    )
    assert retry_turn2["found"] is True
    assert retry_turn2["turn"]["fork_from_session_id"] == root["session_id"]
    assert retry_turn2["turn"]["fork_from_provider_thread_id"] == root["provider_session_id"]


def test_sidebar_collapses_linear_continuation_chain_to_single_card_and_keeps_forks_separate(tmp_path: Path):
    store = _make_store(tmp_path)
    t0 = datetime.now(UTC) - timedelta(minutes=5)
    root = _seed_root_session(store, provider="antigravity", device_id="laptop-a", title="Linear chain root")
    hop1 = _create_continuation(
        store,
        parent_session_id=root["session_id"],
        target_device_id="workstation-b",
        message="Hop 1",
        mechanism="handoff_brief",
        created_at=t0 + timedelta(minutes=1),
    )
    hop2 = _create_continuation(
        store,
        parent_session_id=str(hop1["session_id"]),
        target_device_id="server-c",
        message="Hop 2",
        mechanism="handoff_brief",
        created_at=t0 + timedelta(minutes=2),
    )
    # Give hop2 content so it appears in timeline.
    with Session(bind=store.engine) as orm:
        for sid in (str(hop1["session_id"]), str(hop2["session_id"])):
            card = orm.get(LiveTimelineCard, sid)
            cat = orm.get(LiveSessionCatalog, sid)
            assert card is not None and cat is not None
            card.user_messages = 1
            cat.user_messages = 1
        orm.commit()

    # Also add an unrelated explicit branch (branch_kind="fork") off a separate root: both stay visible.
    fork_root = _seed_root_session(store, provider="claude", device_id="laptop-a", title="Forked root")
    fork_child_sid = str(uuid4())
    fork_child_tid = str(uuid4())
    with Session(bind=store.engine) as orm:
        now = datetime.now(UTC)
        orm.add(
            LiveSessionCatalog(
                session_id=fork_child_sid,
                provider="claude",
                environment="development",
                project="travel",
                device_id="laptop-a",
                device_name="laptop-a",
                cwd="/Users/example/travel",
                started_at=now,
                last_activity_at=now,
                user_messages=1,
                assistant_messages=1,
                tool_calls=0,
                anchor_title="Separate fork",
                anchor_title_source="ai",
                summary_title="Separate fork",
                first_user_message_preview="Explore alternate branch",
                primary_thread_id=fork_child_tid,
                origin_kind="console",
                created_at=now,
                updated_at=now,
            )
        )
        orm.add(
            LiveSession(
                session_id=fork_child_sid,
                owner_id="1",
                provider="claude",
                device_id="laptop-a",
                machine_id="laptop-a",
                state="idle",
                started_at=now,
                last_seen_at=now,
                updated_at=now,
            )
        )
        orm.add(
            LiveSessionThread(
                id=fork_child_tid,
                session_id=fork_child_sid,
                provider="claude",
                device_id="laptop-a",
                cwd="/Users/example/travel",
                provider_config_json="{}",
                parent_session_id=fork_root["session_id"],
                branch_kind="fork",
                is_primary=1,
                created_at=now,
                updated_at=now,
            )
        )
        orm.add(
            LiveTimelineCard(
                session_id=fork_child_sid,
                provider="claude",
                environment="development",
                project="travel",
                device_id="laptop-a",
                cwd="/Users/example/travel",
                started_at=now,
                last_activity_at=now,
                summary_title="Separate fork",
                first_user_message_preview="Explore alternate branch",
                user_messages=1,
                assistant_messages=1,
                tool_calls=0,
                transcript_revision=1,
                archive_state="ready",
                archive_lag_records=0,
                origin_kind="console",
                derived_state="idle",
                derived_revision="1",
                parser_revision="live-catalog-v1",
                updated_at=now,
            )
        )
        orm.commit()

    snapshot = store.list_session_timeline(
        owner_id=1,
        limit=50,
        offset=0,
        days_back=14,
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=False,
        include_automation=False,
        device_id=None,
    )
    timeline = project_catalog_timeline_snapshot(snapshot)
    ids = {card.head.id for card in timeline.sessions}

    # Linear continuation chain collapses to ONLY hop2; root and hop1 are hidden.
    assert str(hop2["session_id"]) in ids
    assert root["session_id"] not in ids
    assert str(hop1["session_id"]) not in ids
    # Fork root AND fork child BOTH remain visible.
    assert fork_root["session_id"] in ids
    assert fork_child_sid in ids

    hop2_card = next(c for c in timeline.sessions if c.head.id == str(hop2["session_id"]))
    assert hop2_card.thread_id == root["session_id"]
    assert hop2_card.continuation_count == 3
    assert hop2_card.started_origin_label == "laptop-a"
    assert hop2_card.head_origin_label == "server-c"
    assert hop2_card.head.timeline_title == "Linear chain root"

    # Tombstoning hop2 exposes hop1 as the new head with continuation_count=2.
    with Session(bind=store.engine) as orm:
        orm.add(
            LiveSessionTombstone(
                session_id=str(hop2["session_id"]),
                deletion_id=str(uuid4()),
                deletion_revision=1,
                reason="user_delete",
                deleted_at=datetime.now(UTC),
                commit_seq=99,
            )
        )
        orm.commit()
    snapshot2 = store.list_session_timeline(
        owner_id=1,
        limit=50,
        offset=0,
        days_back=14,
        project=None,
        provider=None,
        environment=None,
        include_test=False,
        hide_autonomous=False,
        include_automation=False,
        device_id=None,
    )
    timeline2 = project_catalog_timeline_snapshot(snapshot2)
    ids2 = {card.head.id for card in timeline2.sessions}
    assert str(hop1["session_id"]) in ids2
    assert str(hop2["session_id"]) not in ids2
    hop1_card = next(c for c in timeline2.sessions if c.head.id == str(hop1["session_id"]))
    assert hop1_card.continuation_count == 2


def _fake_segment(
    *,
    session_id: UUID,
    provider: str,
    device: str,
    started_at: datetime,
    is_cloning: bool = False,
    receipts: list[dict[str, object]] | None = None,
    has_storage: bool = True,
) -> _SegmentContext:
    sess = SimpleNamespace(
        id=str(session_id),
        provider=provider,
        device_id=device,
        home_label=device,
        origin_label="development",
        environment="development",
        started_at=started_at,
        continuation_kind="continuation" if receipts is not None else None,
        capabilities=SimpleNamespace(target_machine_name=device, live_control_available=True, can_start_turn=True),
        runtime_display=SimpleNamespace(lifecycle="open"),
        session_state=SimpleNamespace(run=None),
        user_messages=2,
        assistant_messages=2,
        tool_calls=0,
    )
    return _SegmentContext(
        session_id=session_id,
        session=sess,
        session_commit_seq="1",
        storage={"session": {"user_messages": 2, "assistant_messages": 2, "tool_calls": 0}} if has_storage else None,
        storage_result={} if has_storage else None,
        receipts=receipts or [],
        facts=[],
        media_refs=[],
        is_cloning_native_fork=is_cloning,
    )


def _make_fake_events(session_id: UUID, specs: list[tuple[str, str, str, datetime]]) -> list[dict[str, object]]:
    gen_id = uuid4()
    epoch_id = uuid4()
    out: list[dict[str, object]] = []
    for idx, (eid, role, text, ts) in enumerate(specs):
        cursor = render_detail_cursor_token(
            RenderDetailCursor(
                session_id=session_id,
                render_generation=gen_id,
                order_time_us=int(ts.timestamp() * 1_000_000),
                machine_id="machine-1",
                provider="antigravity",
                opaque_source_id="src-1",
                source_epoch=epoch_id,
                source_position=idx,
                event_subordinal=0,
            )
        )
        out.append(
            {
                "event_id": eid,
                "cursor": cursor,
                "role": role,
                "content_text": text,
                "timestamp": ts.isoformat(),
                "tool_name": "Bash" if role == "assistant" and text.startswith("TOOL:") else None,
                "tool_call_id": f"tc-{eid}" if role == "assistant" and text.startswith("TOOL:") else None,
                "branch_kind": "main",
            }
        )
    return out


def _install_fake_page_reader(monkeypatch, events_by_session: dict[UUID, list[dict[str, object]]]):
    async def fake_read_page(
        *,
        session_id: UUID,
        owner_id: str,
        cursor: str | None = None,
        anchor: str = "tail",
        limit: int = 50,
        branch_mode: str = "head",
        timing=None,
        retain_product_metrics: bool = True,
    ) -> dict[str, object]:
        all_events = events_by_session.get(session_id, [])
        if cursor is None:
            if anchor == "tail":
                selected = all_events[-limit:] if limit > 0 else []
                has_more = len(all_events) > len(selected)
            else:
                selected = all_events[:limit]
                has_more = len(all_events) > len(selected)
        else:
            decoded = decode_render_detail_cursor_token(cursor)
            if decoded.session_id != session_id:
                raise HTTPException(status_code=422, detail="Cursor belongs to a different session.")
            pos = next((i for i, ev in enumerate(all_events) if ev["cursor"] == cursor), None)
            if pos is None:
                selected = []
                has_more = False
            elif anchor == "tail":
                before = all_events[:pos]
                selected = before[-limit:] if limit > 0 else []
                has_more = len(before) > len(selected)
            else:
                after = all_events[pos + 1 :]
                selected = after[:limit]
                has_more = len(after) > len(selected)
        next_cur = (selected[0]["cursor"] if anchor == "tail" else selected[-1]["cursor"]) if has_more and selected else None
        return {
            "events": selected,
            "total": len(all_events),
            "abandoned_events": 0,
            "generation_id": str(uuid4()),
            "next_cursor": next_cur,
            "has_more": has_more,
        }

    monkeypatch.setattr("zerg.services.storage_v2_workspace.read_storage_v2_session_events_page", fake_read_page)
    monkeypatch.setattr("zerg.routers.agents_storage_v2.read_storage_v2_session_events_page", fake_read_page)


def _item_signatures(items: list[dict[str, object]]) -> list[tuple[str, str]]:
    sigs: list[tuple[str, str]] = []
    for item in items:
        if item["kind"] == "seam":
            sigs.append(("seam", f"{item['parent_origin_label']}->{item['origin_label']}"))
        else:
            ev = item["event"]
            sigs.append(("event", f"{item['session_id']}:{ev['id']}"))
    return sigs


@pytest.mark.asyncio
@pytest.mark.parametrize("page_size", [1, 2, 3, 5, 50])
async def test_stitched_3hop_pagination_exact_equivalence_forward_and_backward(monkeypatch, page_size: int):
    t0 = datetime(2026, 12, 1, 12, 0, 0, tzinfo=UTC)
    sa, sb, sc = uuid4(), uuid4(), uuid4()
    ev_a = _make_fake_events(
        sa,
        [
            ("a1", "user", "First prompt", t0),
            ("a2", "assistant", "TOOL:unfinished_before_seam", t0 + timedelta(seconds=1)),
            ("a3", "assistant", "Reply A", t0 + timedelta(seconds=2)),
        ],
    )
    ev_b = _make_fake_events(
        sb,
        [
            ("b1", "user", "Second hop prompt", t0 + timedelta(minutes=1)),
            ("b2", "assistant", "Reply B", t0 + timedelta(minutes=1, seconds=1)),
        ],
    )
    ev_c = _make_fake_events(
        sc,
        [
            ("c1", "user", "Third hop prompt", t0 + timedelta(minutes=2)),
            ("c2", "assistant", "Reply C", t0 + timedelta(minutes=2, seconds=1)),
        ],
    )
    _install_fake_page_reader(monkeypatch, {sa: ev_a, sb: ev_b, sc: ev_c})

    segments = [
        _fake_segment(session_id=sa, provider="antigravity", device="laptop-a", started_at=t0),
        _fake_segment(session_id=sb, provider="antigravity", device="workstation-b", started_at=t0 + timedelta(minutes=1), receipts=[]),
        _fake_segment(session_id=sc, provider="antigravity", device="server-c", started_at=t0 + timedelta(minutes=2), receipts=[]),
    ]

    expected = [
        ("event", f"{sa}:a1"),
        ("event", f"{sa}:a2"),
        ("event", f"{sa}:a3"),
        ("seam", "laptop-a->workstation-b"),
        ("event", f"{sb}:b1"),
        ("event", f"{sb}:b2"),
        ("seam", "workstation-b->server-c"),
        ("event", f"{sc}:c1"),
        ("event", f"{sc}:c2"),
    ]

    # Backward pagination from tail.
    back_pages: list[list[dict[str, object]]] = []
    cur: str | None = None
    for _ in range(30):
        items, meta, _, _ = await _stitch_projection_page(
            segments, owner_id=1, branch_mode="head", limit=page_size, cursor=cur, anchor="tail", timing=ServerTimingRecorder()
        )
        back_pages.append(items)
        if not meta["has_more"]:
            break
        cur = str(meta["next_cursor"])
    back_pages.reverse()
    back_all = [item for page in back_pages for item in page]
    assert _item_signatures(back_all) == expected

    # Unfinished tool call in ancestor segment A settles to "dropped", never stuck "running".
    a2_item = next(item for item in back_all if item["kind"] == "event" and item["event"]["id"] == "a2")
    assert a2_item["event"]["tool_call_state"] == "dropped"

    # Forward pagination from start.
    fwd_all: list[dict[str, object]] = []
    cur = None
    for _ in range(30):
        items, meta, _, _ = await _stitch_projection_page(
            segments, owner_id=1, branch_mode="head", limit=page_size, cursor=cur, anchor="start", timing=ServerTimingRecorder()
        )
        fwd_all.extend(items)
        if not meta["has_more"]:
            break
        cur = str(meta["next_cursor"])
    assert _item_signatures(fwd_all) == expected


@pytest.mark.asyncio
@pytest.mark.parametrize("page_size", [1, 2, 3, 50])
async def test_claude_native_fork_deduplicates_cloned_parent_prefix_in_both_directions(monkeypatch, page_size: int):
    t0 = datetime(2026, 12, 1, 12, 0, 0, tzinfo=UTC)
    sa, sb = uuid4(), uuid4()
    ev_a = _make_fake_events(
        sa,
        [
            ("p1", "user", "Original question", t0),
            ("p2", "assistant", "Original answer", t0 + timedelta(seconds=1)),
        ],
    )
    # Claude --fork-session copies p1/p2 verbatim at the top of child's JSONL, then appends child's c1/c2.
    ev_b = _make_fake_events(
        sb,
        [
            ("p1", "user", "Original question", t0),
            ("p2", "assistant", "Original answer", t0 + timedelta(seconds=1)),
            ("c1", "user", "Follow up on workstation", t0 + timedelta(minutes=5)),
            ("c2", "assistant", "Workstation reply", t0 + timedelta(minutes=5, seconds=2)),
        ],
    )
    _install_fake_page_reader(monkeypatch, {sa: ev_a, sb: ev_b})

    segments = [
        _fake_segment(session_id=sa, provider="claude", device="laptop-a", started_at=t0),
        _fake_segment(
            session_id=sb,
            provider="claude",
            device="workstation-b",
            started_at=t0 + timedelta(minutes=5),
            is_cloning=True,
            receipts=[{"event_id": "c1", "created_at": (t0 + timedelta(minutes=5)).isoformat(), "text": "Follow up on workstation"}],
        ),
    ]
    expected = [
        ("event", f"{sa}:p1"),
        ("event", f"{sa}:p2"),
        ("seam", "laptop-a->workstation-b"),
        ("event", f"{sb}:c1"),
        ("event", f"{sb}:c2"),
    ]

    back_pages: list[list[dict[str, object]]] = []
    cur: str | None = None
    for _ in range(20):
        items, meta, _, _ = await _stitch_projection_page(
            segments, owner_id=1, branch_mode="head", limit=page_size, cursor=cur, anchor="tail", timing=ServerTimingRecorder()
        )
        back_pages.append(items)
        if not meta["has_more"]:
            break
        cur = str(meta["next_cursor"])
    back_pages.reverse()
    assert _item_signatures([item for page in back_pages for item in page]) == expected

    fwd_all: list[dict[str, object]] = []
    cur = None
    for _ in range(20):
        items, meta, _, _ = await _stitch_projection_page(
            segments, owner_id=1, branch_mode="head", limit=page_size, cursor=cur, anchor="start", timing=ServerTimingRecorder()
        )
        fwd_all.extend(items)
        if not meta["has_more"]:
            break
        cur = str(meta["next_cursor"])
    assert _item_signatures(fwd_all) == expected


@pytest.mark.asyncio
async def test_control_only_empty_head_shows_parent_history_and_seam_immediately(monkeypatch):
    t0 = datetime(2026, 12, 1, 12, 0, 0, tzinfo=UTC)
    sa, sb = uuid4(), uuid4()
    ev_a = _make_fake_events(sa, [("p1", "user", "Hello", t0), ("p2", "assistant", "Hi there", t0 + timedelta(seconds=1))])
    _install_fake_page_reader(monkeypatch, {sa: ev_a})

    segments = [
        _fake_segment(session_id=sa, provider="antigravity", device="laptop-a", started_at=t0, has_storage=True),
        _fake_segment(
            session_id=sb, provider="antigravity", device="workstation-b", started_at=t0 + timedelta(minutes=1), has_storage=False
        ),
    ]
    items, meta, _, _ = await _stitch_projection_page(
        segments, owner_id=1, branch_mode="head", limit=50, cursor=None, anchor="tail", timing=ServerTimingRecorder()
    )
    assert _item_signatures(items) == [
        ("event", f"{sa}:p1"),
        ("event", f"{sa}:p2"),
        ("seam", "laptop-a->workstation-b"),
    ]
    assert meta["has_more"] is False


@pytest.mark.asyncio
async def test_multihop_handoff_brief_walks_entire_ancestor_chain(monkeypatch):
    t0 = datetime(2026, 12, 1, 12, 0, 0, tzinfo=UTC)
    sa, sb = uuid4(), uuid4()
    ev_a = _make_fake_events(
        sa, [("a1", "user", "Original root goal from A", t0), ("a2", "assistant", "Answer from A", t0 + timedelta(seconds=1))]
    )
    ev_b = _make_fake_events(
        sb,
        [
            ("b1", "user", "Second turn on B", t0 + timedelta(minutes=1)),
            ("b2", "assistant", "Answer from B", t0 + timedelta(minutes=1, seconds=1)),
        ],
    )
    _install_fake_page_reader(monkeypatch, {sa: ev_a, sb: ev_b})

    events, _initial = await _load_parent_events_for_brief(session_id=sb, owner_id=1, ancestor_session_ids=[sa, sb])
    texts = [str(ev.get("content_text")) for ev in events]
    assert texts == ["Original root goal from A", "Answer from A", "Second turn on B", "Answer from B"]


@pytest.mark.asyncio
async def test_native_state_freshness_and_deletion_cleanup(tmp_path: Path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_CONTINUATION_STATE_ROOT", str(tmp_path / "cont-state"))
    sid = uuid4()
    thread_id = str(uuid4())
    payload = b"\x28\xb5\x2f\xfd" + b"fake-zstd-payload"
    import hashlib

    digest = hashlib.sha256(payload).hexdigest()

    async def chunks():
        yield payload

    meta = await store_native_state_stream(
        owner_id=42,
        session_id=sid,
        provider="antigravity",
        provider_thread_id=thread_id,
        expected_sha256=digest,
        chunks=chunks(),
        origin_device_id="laptop-a",
    )
    now = datetime.now(UTC)
    assert is_native_state_snapshot_fresh(meta, parent_last_activity_at=now - timedelta(seconds=2)) is True
    assert is_native_state_snapshot_fresh(meta, parent_last_activity_at=now + timedelta(minutes=5)) is False
    assert read_native_state_snapshot(owner_id=42, session_id=sid, provider="antigravity") is not None

    freed = delete_session_native_state(owner_id=42, session_id=sid)
    assert freed > 0
    assert read_native_state_snapshot(owner_id=42, session_id=sid, provider="antigravity") is None

    # Re-create and test whole-owner cleanup.
    async def chunks2():
        yield payload

    await store_native_state_stream(
        owner_id=42,
        session_id=sid,
        provider="antigravity",
        provider_thread_id=thread_id,
        expected_sha256=digest,
        chunks=chunks2(),
    )
    owner_freed = delete_owner_native_state(owner_id=42)
    assert owner_freed > 0
    assert read_native_state_snapshot(owner_id=42, session_id=sid, provider="antigravity") is None


@pytest.mark.asyncio
async def test_event_bodies_authorizes_ancestor_segment_cursors_and_rejects_unrelated(monkeypatch):
    from zerg.services.storage_v2_workspace import read_storage_v2_event_bodies

    t0 = datetime(2026, 12, 1, 12, 0, 0, tzinfo=UTC)
    sa, sb, sx = uuid4(), uuid4(), uuid4()
    ev_a = _make_fake_events(sa, [("a1", "assistant", "TOOL:run", t0)])
    ev_x = _make_fake_events(sx, [("x1", "assistant", "TOOL:other", t0)])

    # Stub read_live_catalog_session to return focus session B with ancestor A.
    focus = SimpleNamespace(
        id=str(sb),
        provider="antigravity",
        _continuation_lineage={"path_session_ids": [str(sa), str(sb)], "forked_session_ids": []},
    )
    monkeypatch.setattr(
        "zerg.services.storage_v2_workspace.read_live_catalog_session",
        lambda sid, owner_id: (focus, None, "1"),
    )

    async def fake_read_page(*, session_id: UUID, owner_id: str, cursor: str | None = None, **kwargs):
        assert session_id == sa
        return {"events": [ev_a[0]]}

    monkeypatch.setattr("zerg.routers.agents_storage_v2._read_storage_v2_session_events_page_admitted", fake_read_page)

    # Ancestor cursor succeeds while viewing head B.
    res = await read_storage_v2_event_bodies(session_id=sb, owner_id=1, cursors=[str(ev_a[0]["cursor"])])
    assert len(res["events"]) == 1
    assert res["events"][0]["id"] == "a1"
    assert res["missing"] == []

    # Unrelated session cursor still fails with 422.
    with pytest.raises(HTTPException) as exc_info:
        await read_storage_v2_event_bodies(session_id=sb, owner_id=1, cursors=[str(ev_x[0]["cursor"])])
    assert exc_info.value.status_code == 422
