"""Startup renames stored rows to the turn/step and follow-up vocabulary, once.

Per-response provider facts were stored as `turn.usage`, `turn.thinking` and
`turn.api_error`; they are step-level (one model request), so they are now
`step.*`. The receipt intent `queue` is now `follow_up`. Like the render-state
reconciliation this is a data fix gated by its own `catalog_meta` marker, so
the catalog schema version and the deployment contract do not move.
"""

from __future__ import annotations

from uuid import uuid4

from sqlalchemy import text

from zerg.catalogd.schema import CATALOG_SCHEMA_VERSION
from zerg.catalogd.schema import VOCABULARY_GENERATION
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema

AT = "2026-12-01 17:00:00"


def _fact(connection, *, session_id: str, epoch: str, position: int, kind: str) -> None:
    connection.execute(
        text(
            "INSERT INTO session_provider_facts (session_id, kind, at, source_epoch, source_position, payload_json, commit_seq, created_at) "
            "VALUES (:sid, :kind, :at, :epoch, :position, '{}', 1, :at)"
        ),
        {"sid": session_id, "kind": kind, "at": AT, "epoch": epoch, "position": position},
    )


def _receipt(connection, *, intent: str) -> str:
    receipt_id = str(uuid4())
    connection.execute(
        text(
            "INSERT INTO live_session_input_receipts (id, owner_id, session_id, provider, intent, status, text, created_at, updated_at) "
            "VALUES (:id, 1, :sid, 'claude', :intent, 'queued', 'hi', :at, :at)"
        ),
        {"id": receipt_id, "sid": str(uuid4()), "intent": intent, "at": AT},
    )
    return receipt_id


def test_startup_renames_step_facts_and_follow_up_intents_once(tmp_path):
    database = tmp_path / "longhouse-live.db"
    engine = create_catalog_engine(database)
    initialize_catalog_schema(engine)
    session_id, epoch = str(uuid4()), str(uuid4())
    with engine.begin() as connection:
        for position, kind in enumerate(("turn.usage", "turn.thinking", "turn.api_error", "turn.end", "turn.duration")):
            _fact(connection, session_id=session_id, epoch=epoch, position=position, kind=kind)
        # The same source line already re-shipped under its step name: the legacy row is a duplicate.
        _fact(connection, session_id=session_id, epoch=epoch, position=9, kind="turn.usage")
        _fact(connection, session_id=session_id, epoch=epoch, position=9, kind="step.usage")
        follow_up = _receipt(connection, intent="queue")
        steer = _receipt(connection, intent="steer")
        connection.execute(text("UPDATE catalog_meta SET vocabulary_generation = NULL WHERE singleton = 1"))
    engine.dispose()

    engine = create_catalog_engine(database)
    metadata = initialize_catalog_schema(engine)
    assert metadata.schema_version == CATALOG_SCHEMA_VERSION
    with engine.connect() as connection:
        kinds = connection.execute(
            text("SELECT source_position, kind FROM session_provider_facts WHERE session_id = :sid ORDER BY source_position"),
            {"sid": session_id},
        ).all()
        intents = dict(connection.execute(text("SELECT id, intent FROM live_session_input_receipts")).all())
        marker = connection.execute(text("SELECT vocabulary_generation FROM catalog_meta WHERE singleton = 1")).scalar_one()
    assert [tuple(row) for row in kinds] == [
        (0, "step.usage"),
        (1, "step.thinking"),
        (2, "step.api_error"),
        (3, "turn.end"),
        (4, "turn.duration"),
        (9, "step.usage"),
    ]
    assert intents == {follow_up: "follow_up", steer: "steer"}
    assert marker == VOCABULARY_GENERATION
    engine.dispose()
