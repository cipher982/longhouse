"""Longhouse sends resolve to the durable events they became, by identity."""

from __future__ import annotations

import json
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import UUID
from uuid import uuid4

from sqlalchemy.orm import Session

from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.models.live_store import LiveConsoleTurn
from zerg.models.live_store import LiveSessionCatalog
from zerg.models.live_store import LiveSessionInputReceipt
from zerg.models.live_store import LiveSessionThread
from zerg.services.live_session_inputs import upsert_live_input_receipt
from zerg.services.session_input_links import dispatched_event_id
from zerg.services.session_input_links import input_event_id
from zerg.services.session_input_links import input_origins_by_event
from zerg.services.session_input_links import user_input_candidates
from zerg.services.storage_v2_workspace import _workspace_envelope


def _seed_delivered_receipt(
    engine, *, session_id: UUID, text: str, client_request_id: str, created_at: datetime, status: str = "delivered"
) -> None:
    with Session(engine) as db:
        if db.get(LiveSessionCatalog, str(session_id)) is None:
            db.add(
                LiveSessionCatalog(
                    session_id=str(session_id),
                    provider="claude",
                    environment="production",
                    project="longhouse",
                    device_id="cinder",
                    cwd="/workspace/longhouse",
                    started_at=created_at,
                    last_activity_at=created_at,
                    primary_thread_id=str(uuid4()),
                )
            )
        receipt = upsert_live_input_receipt(
            db,
            owner_id=7,
            session_id=session_id,
            provider="claude",
            text=text,
            intent="auto",
            status=status,
            client_request_id=client_request_id,
            now=created_at,
        )
        # The upsert stamps wall-clock time; the link rule is about when the send was accepted.
        receipt.created_at = created_at
        db.commit()


def _candidate(event_id: str, text: str, at: datetime) -> dict[str, object]:
    # The catalogd handler parses wire timestamps before the store sees them.
    return {"event_id": event_id, "timestamp": at, "text": text}


def _event(event_id: str, cursor: str, role: str, text: str) -> dict[str, object]:
    return {
        "event_id": event_id,
        "cursor": cursor,
        "role": role,
        "content_text": text,
        "timestamp": "2026-09-01T12:00:00+00:00",
        "tool_name": None,
        "tool_call_id": None,
        "tool_input_json": None,
        "tool_output_text": None,
        "branch_kind": None,
    }


def test_user_input_candidates_keep_only_user_text_events():
    at_us = int(datetime(2026, 9, 1, 12, 0, tzinfo=UTC).timestamp() * 1_000_000)
    records = [
        SimpleNamespace(role="user", tool_name=None, content_text="  ship   it ", event_id="u-1", order_time_us=at_us),
        SimpleNamespace(role="user", tool_name="Bash", content_text="tool result", event_id="t-1", order_time_us=at_us),
        SimpleNamespace(role="assistant", tool_name=None, content_text="done", event_id="a-1", order_time_us=at_us),
        SimpleNamespace(role="user", tool_name=None, content_text="   ", event_id="u-2", order_time_us=at_us),
        {"role": "user", "tool_name": None, "content_text": "wire dict", "event_id": "u-3", "order_time_us": at_us},
    ]
    candidates = user_input_candidates(records)
    assert [candidate["event_id"] for candidate in candidates] == ["u-1", "u-3"]
    assert candidates[0]["timestamp"] == "2026-09-01T12:00:00+00:00"


def test_store_links_delivered_receipts_to_matching_user_events(tmp_path):
    engine = create_catalog_engine(tmp_path / "links.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    _seed_delivered_receipt(engine, session_id=session_id, text="fix the  flaky test", client_request_id="req-1", created_at=sent_at)
    _seed_delivered_receipt(
        engine, session_id=session_id, text="then ship", client_request_id="req-2", created_at=sent_at + timedelta(seconds=30)
    )
    _seed_delivered_receipt(
        engine, session_id=session_id, text="never delivered", client_request_id="req-3", created_at=sent_at, status="failed"
    )
    store = CatalogStore(engine)

    result = store.link_input_receipts_to_events(
        session_id=str(session_id),
        candidates=[
            # Earlier than the receipt by more than the clock-skew allowance: a prior turn with the same words.
            _candidate("old-echo", "fix the flaky test", sent_at - timedelta(minutes=5)),
            _candidate("echo-1", "fix the flaky test\n", sent_at + timedelta(seconds=2)),
            _candidate("echo-2", "then ship", sent_at + timedelta(seconds=31)),
            _candidate("unrelated", "never delivered", sent_at + timedelta(seconds=1)),
        ],
        observed_at=sent_at + timedelta(minutes=1),
    )

    linked = {entry["client_request_id"]: entry["durable_event_id"] for entry in result["linked"]}
    assert linked == {"req-1": "echo-1", "req-2": "echo-2"}

    receipts = store.list_session_input_receipts(session_id=str(session_id))["receipts"]
    by_request = {receipt["client_request_id"]: receipt for receipt in receipts}
    assert by_request["req-1"]["durable_event_id"] == "echo-1"
    assert by_request["req-2"]["durable_event_id"] == "echo-2"
    assert by_request["req-3"]["durable_event_id"] is None

    # A second batch with the same text does not steal an already-linked receipt.
    again = store.link_input_receipts_to_events(
        session_id=str(session_id),
        candidates=[_candidate("echo-1-dup", "fix the flaky test", sent_at + timedelta(seconds=3))],
        observed_at=sent_at + timedelta(minutes=2),
    )
    assert again["linked"] == []


def test_unmatched_earlier_duplicate_cannot_claim_later_echo(tmp_path):
    engine = create_catalog_engine(tmp_path / "duplicate-links.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    first = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    _seed_delivered_receipt(
        engine,
        session_id=session_id,
        text="same words",
        client_request_id="older",
        created_at=first,
    )
    _seed_delivered_receipt(
        engine,
        session_id=session_id,
        text="same words",
        client_request_id="newer",
        created_at=first + timedelta(seconds=30),
    )

    result = CatalogStore(engine).link_input_receipts_to_events(
        session_id=str(session_id),
        candidates=[_candidate("later-echo", "same words", first + timedelta(seconds=31))],
        observed_at=first + timedelta(minutes=1),
    )

    assert result["linked"] == []


def test_one_receipt_with_two_same_text_echoes_remains_unlinked(tmp_path):
    engine = create_catalog_engine(tmp_path / "one-receipt-two-echoes.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    _seed_delivered_receipt(
        engine,
        session_id=session_id,
        text="same words",
        client_request_id="request-1",
        created_at=sent_at,
    )
    try:
        result = CatalogStore(engine).link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[
                _candidate("echo-a", "same words", sent_at + timedelta(seconds=10)),
                _candidate("echo-b", "same words", sent_at + timedelta(seconds=11)),
            ],
            observed_at=sent_at + timedelta(minutes=1),
        )
        receipts = CatalogStore(engine).list_session_input_receipts(session_id=str(session_id))["receipts"]

        assert result["linked"] == []
        assert receipts[0]["durable_event_id"] is None
    finally:
        engine.dispose()


def test_two_receipts_with_two_same_text_echoes_remain_unlinked(tmp_path):
    engine = create_catalog_engine(tmp_path / "two-receipts-two-echoes.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    for index in range(2):
        _seed_delivered_receipt(
            engine,
            session_id=session_id,
            text="same words",
            client_request_id=f"request-{index}",
            created_at=sent_at + timedelta(seconds=index),
        )
    try:
        result = CatalogStore(engine).link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[
                _candidate("echo-a", "same words", sent_at + timedelta(seconds=10)),
                _candidate("echo-b", "same words", sent_at + timedelta(seconds=11)),
            ],
            observed_at=sent_at + timedelta(minutes=1),
        )
        receipts = CatalogStore(engine).list_session_input_receipts(session_id=str(session_id))["receipts"]

        assert result["linked"] == []
        assert all(receipt["durable_event_id"] is None for receipt in receipts)
    finally:
        engine.dispose()


def test_console_cancel_updates_receipt_and_turn_atomically(tmp_path):
    engine = create_catalog_engine(tmp_path / "console-cancel.db")
    initialize_catalog_schema(engine)
    session_id = str(uuid4())
    thread_id = str(uuid4())
    receipt_id = str(uuid4())
    turn_id = str(uuid4())
    now = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    with Session(engine) as db:
        db.add(
            LiveSessionCatalog(
                session_id=session_id,
                provider="claude",
                environment="production",
                origin_kind="console",
                primary_thread_id=thread_id,
                started_at=now,
            )
        )
        db.add(
            LiveSessionThread(
                id=thread_id,
                session_id=session_id,
                provider="claude",
                device_id="cinder",
                cwd="/workspace/longhouse",
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveSessionInputReceipt(
                id=receipt_id,
                owner_id=7,
                session_id=session_id,
                thread_id=thread_id,
                provider="claude",
                client_request_id="console-cancel-1",
                intent="auto",
                status="queued",
                text="cancel me",
                created_at=now,
                updated_at=now,
            )
        )
        db.add(
            LiveConsoleTurn(
                id=turn_id,
                session_id=session_id,
                thread_id=thread_id,
                receipt_id=receipt_id,
                state="queued",
                provider="claude",
                device_id="cinder",
                cwd="/workspace/longhouse",
                created_at=now,
                updated_at=now,
            )
        )
        db.commit()

    result = CatalogStore(engine).cancel_input_receipt(session_id=session_id, receipt_id=receipt_id)

    assert result["cancelled"] is True
    assert result["receipt"]["status"] == "cancelled"
    assert result["receipt"]["turn"]["turn_id"] == turn_id
    assert result["receipt"]["turn"]["state"] == "cancelled"
    with Session(engine) as db:
        assert db.get(LiveSessionInputReceipt, receipt_id).status == "cancelled"
        assert db.get(LiveConsoleTurn, turn_id).state == "cancelled"


def test_linker_matches_claude_channel_echo_to_the_clean_submitted_text(tmp_path):
    engine = create_catalog_engine(tmp_path / "channel-links.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 9, 1, 12, 0, tzinfo=UTC)
    text = "Please inspect the changed brake hose."
    wrapped = f'<channel source="longhouse-channel" injected_by="longhouse">\n{text}\n</channel>'
    _seed_delivered_receipt(
        engine,
        session_id=session_id,
        text=text,
        client_request_id="ios-steer-1",
        created_at=sent_at,
    )
    records = [
        SimpleNamespace(
            role="user",
            tool_name=None,
            content_text=wrapped,
            event_id="channel-echo",
            order_time_us=int(sent_at.timestamp() * 1_000_000),
        )
    ]

    candidates = user_input_candidates(records)
    assert candidates[0]["text"] == text
    catalog_candidates = [
        {
            **candidates[0],
            "timestamp": datetime.fromisoformat(candidates[0]["timestamp"]),
        }
    ]
    result = CatalogStore(engine).link_input_receipts_to_events(
        session_id=str(session_id),
        candidates=catalog_candidates,
        observed_at=sent_at + timedelta(seconds=2),
    )

    assert [(entry["client_request_id"], entry["durable_event_id"]) for entry in result["linked"]] == [("ios-steer-1", "channel-echo")]


def test_workspace_envelope_stamps_input_origin_and_lists_receipts():
    session_id = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        capabilities=SimpleNamespace(live_control_available=True, can_start_turn=True),
        model_dump=lambda mode: {"id": str(session_id)},
    )
    receipts = [
        {
            "client_request_id": "req-1",
            "intent": "auto",
            "status": "delivered",
            "text": "fix the flaky test",
            "origin": "user",
            "created_at": "2026-09-01T12:00:00+00:00",
            "event_id": "echo-1",
        },
        {
            "client_request_id": "req-9",
            "intent": "auto",
            "status": "queued",
            "text": "follow up",
            "origin": "user",
            "created_at": "2026-09-01T12:01:00+00:00",
            "event_id": None,
        },
    ]
    events = [
        _event("echo-1", "c1", "user", "fix the flaky test"),
        _event("reply-1", "c2", "assistant", "on it"),
    ]
    envelope = _workspace_envelope(
        owner_id=7,
        session_id=str(session_id),
        session=session,
        session_commit_seq="7",
        branch_mode="head",
        anchor="tail",
        cursor=None,
        storage={"commit_seq": "3", "session": {"updated_at": "2026-09-01T12:00:00+00:00"}},
        page={"events": events, "total": 2, "generation_id": "g1", "next_cursor": None},
        receipts=receipts,
    )
    items = envelope["projection"]["items"]
    assert items[0]["event"]["input_origin"] == {
        "authored_via": "longhouse",
        "origin": "user",
        "session_input_id": None,
        "client_request_id": "req-1",
        "attachment_urls": [],
    }
    assert items[1]["event"]["input_origin"] is None
    assert envelope["session"]["input_receipts"] == receipts


def test_input_origins_by_event_keeps_first_receipt_per_event():
    origins = input_origins_by_event(
        [
            {"client_request_id": "req-a", "event_id": "e1", "origin": "wake"},
            {"client_request_id": "req-b", "event_id": "e1", "origin": "user"},
            {"client_request_id": "req-c", "event_id": None, "origin": "user"},
        ]
    )
    assert origins == {
        "e1": {
            "authored_via": "longhouse",
            "origin": "wake",
            "session_input_id": None,
            "client_request_id": "req-a",
            "attachment_urls": [],
        }
    }


def test_input_origins_name_each_attached_image_when_the_session_is_known():
    origins = input_origins_by_event(
        [{"client_request_id": "req-a.1", "event_id": "e1", "attachment_count": 2}],
        "11111111-1111-1111-1111-111111111111",
    )
    assert origins["e1"]["attachment_urls"] == [
        "/api/sessions/11111111-1111-1111-1111-111111111111/input-attachments/req-a.1/0",
        "/api/sessions/11111111-1111-1111-1111-111111111111/input-attachments/req-a.1/1",
    ]
    unsafe = input_origins_by_event([{"client_request_id": "a/b", "event_id": "e", "attachment_count": 1}], "s")
    assert unsafe["e"]["attachment_urls"] == []
    assert input_origins_by_event([{"client_request_id": "r", "event_id": "e", "attachment_count": 2}])["e"]["attachment_urls"] == []


def test_input_origins_sign_each_attachment_url_for_the_owner(monkeypatch):
    from zerg.auth.media_url_tokens import parse_media_url_token
    from zerg.services.session_input_links import input_attachment_token_subject

    monkeypatch.setenv("JWT_SECRET", "test-secret-for-attachment-url-tokens")
    session_id = "11111111-1111-1111-1111-111111111111"
    origins = input_origins_by_event([{"client_request_id": "req-a", "event_id": "e1", "attachment_count": 2}], session_id, 7)
    urls = origins["e1"]["attachment_urls"]
    assert [u.split("?mt=")[0] for u in urls] == [
        f"/api/sessions/{session_id}/input-attachments/req-a/0",
        f"/api/sessions/{session_id}/input-attachments/req-a/1",
    ]
    for index, url in enumerate(urls):
        token = url.split("?mt=")[1]
        assert parse_media_url_token(token, sha256=input_attachment_token_subject(session_id, "req-a", index)) == 7
        assert parse_media_url_token(token, sha256=input_attachment_token_subject(session_id, "req-a", index + 1)) is None


def _seed_unknown_receipt(engine, *, session_id: UUID, text: str, client_request_id: str, created_at: datetime, error: dict) -> str:
    _seed_delivered_receipt(
        engine, session_id=session_id, text=text, client_request_id=client_request_id, created_at=created_at, status="delivering"
    )
    with Session(engine) as db:
        receipt = db.query(LiveSessionInputReceipt).filter_by(client_request_id=client_request_id).one()
        receipt.status = "failed"
        receipt.delivery_request_id = "delivery-1"
        receipt.error_json = json.dumps(error)
        db.commit()
        return str(receipt.id)


def test_transcript_echo_settles_a_receipt_whose_delivery_was_unknown(tmp_path):
    """david010, 2026-12-03: the message reached Claude, the sweeper said
    delivery_unknown, and the receipt kept saying failed after its echo linked."""
    engine = create_catalog_engine(tmp_path / "unknown-links.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 16, 0, 2, tzinfo=UTC)
    _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="rebase is still running?",
        client_request_id="swept",
        created_at=sent_at,
        error={"code": "delivery_unknown", "reason": "delivering_expired", "message": "no answer"},
    )
    _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="route said unknown",
        client_request_id="route-unknown",
        created_at=sent_at,
        error={"message": "delivery_unknown: the control response was lost"},
    )
    _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="refused",
        client_request_id="refused",
        created_at=sent_at,
        error={"message": "session_not_attached"},
    )
    _seed_delivered_receipt(
        engine, session_id=session_id, text="in flight", client_request_id="delivering", created_at=sent_at, status="delivering"
    )
    store = CatalogStore(engine)

    result = store.link_input_receipts_to_events(
        session_id=str(session_id),
        candidates=[
            _candidate("echo-swept", "rebase is still running?", sent_at + timedelta(seconds=2)),
            _candidate("echo-route", "route said unknown", sent_at + timedelta(seconds=2)),
            _candidate("echo-refused", "refused", sent_at + timedelta(seconds=2)),
            _candidate("echo-delivering", "in flight", sent_at + timedelta(seconds=2)),
        ],
        observed_at=sent_at + timedelta(minutes=2),
    )

    linked = {entry["client_request_id"] for entry in result["linked"]}
    assert linked == {"swept", "route-unknown", "delivering"}
    receipts = {row["client_request_id"]: row for row in store.list_session_input_receipts(session_id=str(session_id))["receipts"]}
    for request_id in ("swept", "route-unknown", "delivering"):
        assert receipts[request_id]["status"] == "delivered"
        assert not receipts[request_id].get("last_error")
    assert receipts["refused"]["status"] == "failed"
    assert receipts["refused"]["durable_event_id"] is None


def test_late_delivered_finish_overrides_an_unknown_verdict_only(tmp_path):
    engine = create_catalog_engine(tmp_path / "late-finish.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 16, 0, 2, tzinfo=UTC)
    unknown_id = _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="late",
        client_request_id="late",
        created_at=sent_at,
        error={"code": "delivery_unknown", "reason": "delivering_expired", "message": "no answer"},
    )
    refused_id = _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="refused",
        client_request_id="refused",
        created_at=sent_at,
        error={"message": "session_not_attached"},
    )
    store = CatalogStore(engine)

    late = store.finish_queued_input(receipt_id=unknown_id, delivery_request_id="delivery-1", status="delivered", error=None)
    refused = store.finish_queued_input(receipt_id=refused_id, delivery_request_id="delivery-1", status="delivered", error=None)

    assert late["changed"] is True
    assert late["receipt"]["status"] == "delivered"
    assert refused["changed"] is False


# --- Linking by identity -------------------------------------------------------


def test_input_event_id_is_the_one_the_machine_agent_derives():
    # Pinned on both sides: engine/src/input_identity.rs pins the same value.
    assert input_event_id("8F2C0A51-7D3E-4B9A-9C61-2E4F5A6B7C8D", "req-1") == "ad4f4608-ba88-5f02-8b39-76f18a763742"
    assert input_event_id("8f2c0a51-7d3e-4b9a-9c61-2e4f5a6b7c8d", "req-1") == "ad4f4608-ba88-5f02-8b39-76f18a763742"


def test_dispatched_event_id_reads_only_a_plain_id():
    assert dispatched_event_id({"transcript_event_id": "row-1"}) == "row-1"
    assert dispatched_event_id({"transcript_event_id": ""}) is None
    assert dispatched_event_id({"transcript_event_id": 7}) is None
    assert dispatched_event_id({}) is None
    assert dispatched_event_id(None) is None


def test_the_same_words_sent_twice_link_each_send_to_its_own_row_by_identity(tmp_path):
    """Text and time cannot tell two identical sends apart; the id each row carries does."""
    engine = create_catalog_engine(tmp_path / "identity-repeat.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    for index in range(2):
        _seed_delivered_receipt(
            engine, session_id=session_id, text="yes", client_request_id=f"request-{index}", created_at=sent_at + timedelta(seconds=index)
        )
    try:
        store = CatalogStore(engine)
        # The second row lands first: identity, not order, decides.
        result = store.link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[
                _candidate(input_event_id(session_id, "request-1"), "yes", sent_at + timedelta(seconds=11)),
                _candidate(input_event_id(session_id, "request-0"), "yes", sent_at + timedelta(seconds=10)),
            ],
            observed_at=sent_at + timedelta(minutes=1),
        )
        receipts = {row["client_request_id"]: row for row in store.list_session_input_receipts(session_id=str(session_id))["receipts"]}

        assert {entry["client_request_id"] for entry in result["linked"]} == {"request-0", "request-1"}
        assert receipts["request-0"]["durable_event_id"] == input_event_id(session_id, "request-0")
        assert receipts["request-1"]["durable_event_id"] == input_event_id(session_id, "request-1")
    finally:
        engine.dispose()


def test_an_event_linked_by_identity_never_also_links_by_text(tmp_path):
    engine = create_catalog_engine(tmp_path / "identity-first.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    _seed_delivered_receipt(engine, session_id=session_id, text="yes", client_request_id="console", created_at=sent_at)
    _seed_delivered_receipt(engine, session_id=session_id, text="yes", client_request_id="other", created_at=sent_at)
    try:
        store = CatalogStore(engine)
        result = store.link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[_candidate(input_event_id(session_id, "console"), "yes", sent_at + timedelta(seconds=2))],
            observed_at=sent_at + timedelta(minutes=1),
        )
        receipts = {row["client_request_id"]: row for row in store.list_session_input_receipts(session_id=str(session_id))["receipts"]}

        assert [entry["client_request_id"] for entry in result["linked"]] == ["console"]
        assert receipts["other"]["durable_event_id"] is None
    finally:
        engine.dispose()


def test_a_named_row_settles_the_send_and_takes_its_event_out_of_text_matching(tmp_path):
    """Claude Helm: the Machine Agent reads the row its send became and names it in the send's result."""
    engine = create_catalog_engine(tmp_path / "identity-finish.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    first = _seed_unknown_receipt(
        engine, session_id=session_id, text="yes", client_request_id="first", created_at=sent_at, error={"code": "delivery_unknown"}
    )
    with Session(engine) as db:
        db.query(LiveSessionInputReceipt).filter_by(id=first).update({"status": "delivering", "error_json": None})
        db.commit()
    second = _seed_unknown_receipt(
        engine,
        session_id=session_id,
        text="yes",
        client_request_id="second",
        created_at=sent_at + timedelta(seconds=30),
        error={"code": "delivery_unknown"},
    )
    with Session(engine) as db:
        db.query(LiveSessionInputReceipt).filter_by(id=second).update({"status": "delivering", "error_json": None})
        db.commit()
    try:
        store = CatalogStore(engine)
        before = store.read_input_receipt(owner_id=7, session_id=str(session_id), client_request_id="first")["commit_seq"]

        finished = store.finish_queued_input(
            receipt_id=first, delivery_request_id="delivery-1", status="delivered", error=None, durable_event_id="row-first"
        )
        assert finished["changed"] is True
        assert finished["receipt"]["status"] == "delivered"
        assert finished["receipt"]["durable_event_id"] == "row-first"
        assert int(finished["commit_seq"]) > int(before)
        # A replayed finish changes nothing.
        replay = store.finish_queued_input(
            receipt_id=first, delivery_request_id="delivery-1", status="delivered", error=None, durable_event_id="row-first"
        )
        assert replay["changed"] is False

        # Both rows arrive; the first is taken, so the second send's row is the only "yes" left for it.
        store.finish_queued_input(receipt_id=second, delivery_request_id="delivery-1", status="delivered", error=None)
        result = store.link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[
                _candidate("row-first", "yes", sent_at + timedelta(seconds=1)),
                _candidate("row-second", "yes", sent_at + timedelta(seconds=31)),
            ],
            observed_at=sent_at + timedelta(minutes=1),
        )
        receipts = {row["client_request_id"]: row for row in store.list_session_input_receipts(session_id=str(session_id))["receipts"]}
        assert [entry["client_request_id"] for entry in result["linked"]] == ["second"]
        assert receipts["first"]["durable_event_id"] == "row-first"
        assert receipts["second"]["durable_event_id"] == "row-second"
    finally:
        engine.dispose()


def test_a_named_row_replaces_a_text_link_that_guessed_otherwise(tmp_path):
    engine = create_catalog_engine(tmp_path / "identity-overrides.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    receipt_id = _seed_unknown_receipt(
        engine, session_id=session_id, text="yes", client_request_id="mine", created_at=sent_at, error={"code": "delivery_unknown"}
    )
    try:
        store = CatalogStore(engine)
        # The terminal typed the same words first and text/time took that row.
        store.link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[_candidate("row-typed", "yes", sent_at + timedelta(seconds=1))],
            observed_at=sent_at + timedelta(seconds=5),
        )
        assert store.list_session_input_receipts(session_id=str(session_id))["receipts"][0]["durable_event_id"] == "row-typed"

        finished = store.finish_queued_input(
            receipt_id=receipt_id, delivery_request_id="delivery-1", status="delivered", error=None, durable_event_id="row-mine"
        )

        assert finished["changed"] is True
        assert finished["receipt"]["durable_event_id"] == "row-mine"
    finally:
        engine.dispose()


def test_a_failed_send_takes_no_identity(tmp_path):
    engine = create_catalog_engine(tmp_path / "identity-failed.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    receipt_id = _seed_unknown_receipt(
        engine, session_id=session_id, text="yes", client_request_id="mine", created_at=sent_at, error={"code": "delivery_unknown"}
    )
    with Session(engine) as db:
        db.query(LiveSessionInputReceipt).filter_by(id=receipt_id).update({"status": "delivering", "error_json": None})
        db.commit()
    try:
        store = CatalogStore(engine)
        finished = store.finish_queued_input(receipt_id=receipt_id, delivery_request_id="delivery-1", status="failed", error="refused")
        assert finished["receipt"]["status"] == "failed"
        assert finished["receipt"]["durable_event_id"] is None
    finally:
        engine.dispose()


def _delivering(engine, *, session_id: UUID, text: str, client_request_id: str, created_at: datetime) -> str:
    receipt_id = _seed_unknown_receipt(
        engine, session_id=session_id, text=text, client_request_id=client_request_id, created_at=created_at, error={}
    )
    with Session(engine) as db:
        db.query(LiveSessionInputReceipt).filter_by(id=receipt_id).update({"status": "delivering", "error_json": None})
        db.commit()
    return receipt_id


def test_a_send_queued_behind_a_running_turn_links_to_the_row_its_command_names_later(tmp_path):
    """Claude Helm: both sends returned before Claude Code wrote either row, so text and time tie."""
    engine = create_catalog_engine(tmp_path / "identity-late.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    first = _delivering(engine, session_id=session_id, text="yes", client_request_id="first", created_at=sent_at)
    second = _delivering(engine, session_id=session_id, text="yes", client_request_id="second", created_at=sent_at + timedelta(seconds=2))
    try:
        store = CatalogStore(engine)
        for receipt_id, command_id in ((first, "cmd-first"), (second, "cmd-second")):
            finished = store.finish_queued_input(
                receipt_id=receipt_id, delivery_request_id="delivery-1", status="delivered", error=None, control_command_id=command_id
            )
            assert finished["receipt"]["durable_event_id"] is None
        # Both rows reach ingest: two sends of the same words, so text and time link neither.
        result = store.link_input_receipts_to_events(
            session_id=str(session_id),
            candidates=[
                _candidate("row-first", "yes", sent_at + timedelta(seconds=10)),
                _candidate("row-second", "yes", sent_at + timedelta(seconds=20)),
            ],
            observed_at=sent_at + timedelta(seconds=21),
        )
        assert result["linked"] == []

        # Another owner's machine cannot name a row for this send, nor an unknown command.
        assert store.link_late_dispatched_event(owner_id=8, control_command_id="cmd-first", durable_event_id="row-x")["linked"] is False
        assert store.link_late_dispatched_event(owner_id=7, control_command_id="cmd-other", durable_event_id="row-x")["linked"] is False

        before = int(store.read_input_receipt(owner_id=7, session_id=str(session_id), client_request_id="first")["commit_seq"])
        linked = store.link_late_dispatched_event(owner_id=7, control_command_id="cmd-second", durable_event_id="row-second")
        assert linked["linked"] is True and linked["receipt_id"] == second
        assert int(linked["commit_seq"]) > before
        assert store.link_late_dispatched_event(owner_id=7, control_command_id="cmd-first", durable_event_id="row-first")["linked"] is True
        # Named again (a replayed follow-up): nothing changes.
        assert store.link_late_dispatched_event(owner_id=7, control_command_id="cmd-first", durable_event_id="row-first")["linked"] is False

        receipts = {row["client_request_id"]: row for row in store.list_session_input_receipts(session_id=str(session_id))["receipts"]}
        assert receipts["first"]["durable_event_id"] == "row-first"
        assert receipts["second"]["durable_event_id"] == "row-second"
        assert {receipts["first"]["status"], receipts["second"]["status"]} == {"delivered"}
    finally:
        engine.dispose()


def test_a_failed_send_records_no_command_for_a_late_row(tmp_path):
    engine = create_catalog_engine(tmp_path / "identity-late-failed.db")
    initialize_catalog_schema(engine)
    session_id = uuid4()
    sent_at = datetime(2026, 12, 3, 12, 0, tzinfo=UTC)
    receipt_id = _delivering(engine, session_id=session_id, text="yes", client_request_id="mine", created_at=sent_at)
    try:
        store = CatalogStore(engine)
        store.finish_queued_input(receipt_id=receipt_id, delivery_request_id="delivery-1", status="failed", error="refused")
        assert store.link_late_dispatched_event(owner_id=7, control_command_id="cmd-mine", durable_event_id="row-x")["linked"] is False
    finally:
        engine.dispose()


def test_only_a_result_naming_a_row_is_a_late_link(monkeypatch):
    import asyncio

    from zerg.services import catalogd_supervisor
    from zerg.services.session_input_links import link_late_transcript_event

    calls: list[tuple[str, dict]] = []

    class _Catalog:
        async def call(self, method, params, timeout_seconds):
            calls.append((method, params))
            return {"linked": True, "receipt_id": "r", "commit_seq": "9"}

    monkeypatch.setattr(catalogd_supervisor, "get_catalogd_client", lambda: _Catalog())
    late = {"type": "command_result", "command_id": "cmd-1", "ok": True, "result": {"transcript_event_id": "row-1"}}

    assert asyncio.run(link_late_transcript_event(late, owner_id=7)) is True
    assert calls == [("session.input.link_late_event.v2", {"owner_id": 7, "control_command_id": "cmd-1", "durable_event_id": "row-1"})]
    # Anything else is some other command's result, for the operation reconciler.
    for other in (
        {"type": "command_result", "command_id": "cmd-1", "ok": True, "result": {"exit_code": 0}},
        {"type": "command_result", "command_id": "cmd-1", "ok": False, "error": {"code": "x"}},
        {"type": "command_result", "ok": True, "result": {"transcript_event_id": "row-1"}},
    ):
        assert asyncio.run(link_late_transcript_event(other, owner_id=7)) is False
    assert len(calls) == 1
