"""`_raw_transcript_heads` answers exactly what the grouped read did, by index walk."""

from __future__ import annotations

import random
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import uuid4

from sqlalchemy import case
from sqlalchemy import event
from sqlalchemy import func
from sqlalchemy import insert
from sqlalchemy import select

from zerg.catalogd.models import RawObject
from zerg.catalogd.models import RenderObject
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import _raw_transcript_heads


def _grouped_reference(connection, session_ids):
    """The read this replaced, kept verbatim as the oracle."""
    return {
        str(row["session_id"]): (row["source_revision"], row["last_append_at"])
        for row in connection.execute(
            select(
                RawObject.session_id,
                func.max(
                    case(
                        (
                            select(RenderObject.object_id)
                            .where(
                                RenderObject.source_envelope_id == RawObject.envelope_id,
                                RenderObject.retired_at.is_(None),
                            )
                            .exists(),
                            RawObject.commit_seq,
                        ),
                        else_=None,
                    )
                ).label("source_revision"),
                func.max(RawObject.sealed_at).label("last_append_at"),
            )
            .where(RawObject.session_id.in_(session_ids), RawObject.retired_at.is_(None))
            .group_by(RawObject.session_id)
        ).mappings()
    }


def _raw_row(*, session_id, envelope_id, commit_seq, sealed_at, retired):
    return {
        "envelope_id": envelope_id,
        "tenant_id": "t",
        "session_id": session_id,
        "machine_id": "m",
        "provider": "claude",
        "opaque_source_id": session_id,
        "source_epoch": envelope_id[:36],
        "range_kind": "lines",
        "range_start": str(commit_seq),
        "range_end": str(commit_seq + 1),
        "record_count": 1,
        "record_hashes_hash": "h",
        "object_hash": envelope_id,
        "payload_hash": "p",
        "compressed_hash": "c",
        "object_path": "x",
        "uncompressed_size": 1,
        "compressed_size": 1,
        "commit_seq": commit_seq,
        "sealed_at": sealed_at,
        "created_at": sealed_at,
        "retired_at": sealed_at if retired else None,
    }


def _render_row(*, session_id, envelope_id, commit_seq, retired, now):
    return {
        "object_id": uuid4().hex,
        "generation_id": str(uuid4()),
        "session_id": session_id,
        "source_envelope_id": envelope_id,
        "object_hash": uuid4().hex,
        "payload_hash": "p",
        "object_path": "x",
        "uncompressed_size": 1,
        "compressed_size": 1,
        "event_count": 1,
        "commit_seq": commit_seq,
        "created_at": now,
        "retired_at": now if retired else None,
    }


def test_index_walk_matches_the_grouped_read(tmp_path):
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    rng = random.Random(7)
    base = datetime(2026, 11, 1, tzinfo=UTC)
    sessions = [str(uuid4()) for _ in range(12)]
    raws, renders = [], []
    commit_seq = 0
    for index, session_id in enumerate(sessions):
        for _ in range(rng.randint(0 if index == 0 else 1, 40)):  # session 0 may have no rows
            commit_seq += rng.randint(1, 3)
            envelope_id = uuid4().hex
            # sealed_at is not in commit order: machines seal, the host commits later.
            sealed_at = base + timedelta(seconds=rng.randint(0, 10_000))
            retired = rng.random() < 0.2
            raws.append(
                _raw_row(session_id=session_id, envelope_id=envelope_id, commit_seq=commit_seq, sealed_at=sealed_at, retired=retired)
            )
            kind = rng.random()
            if kind < 0.6:  # rendered
                renders.append(_render_row(session_id=session_id, envelope_id=envelope_id, commit_seq=commit_seq, retired=False, now=base))
            elif kind < 0.75:  # render retired: no longer counts
                renders.append(_render_row(session_id=session_id, envelope_id=envelope_id, commit_seq=commit_seq, retired=True, now=base))
            # else: raw-only envelope (Cursor projection), never counts toward source_revision
    # One session whose every raw object is retired drops out entirely.
    dead = str(uuid4())
    raws.append(_raw_row(session_id=dead, envelope_id=uuid4().hex, commit_seq=commit_seq + 1, sealed_at=base, retired=True))
    with engine.begin() as connection:
        connection.execute(insert(RawObject.__table__), raws)
        if renders:
            connection.execute(insert(RenderObject.__table__), renders)
    asked = [*sessions, dead, str(uuid4()), sessions[3]]  # unknown and duplicate ids too
    with engine.connect() as connection:
        expected = _grouped_reference(connection, asked)
        got = {key: (row["source_revision"], row["last_append_at"]) for key, row in _raw_transcript_heads(connection, asked).items()}
    assert got == expected
    assert dead not in got
    assert _raw_transcript_heads(engine.connect(), []) == {}


def test_each_session_is_one_bounded_walk(tmp_path):
    """The plan walks the session indexes; it never scans or sorts a session's rows."""
    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    plans: list[str] = []

    @event.listens_for(engine, "before_cursor_execute")
    def capture(conn, cursor, statement, parameters, context, executemany):
        if "json_each" in statement and "raw_objects" in statement:
            plans.extend(str(row[-1]) for row in cursor.connection.execute(f"EXPLAIN QUERY PLAN {statement}", parameters).fetchall())

    with engine.connect() as connection:
        _raw_transcript_heads(connection, [str(uuid4()), str(uuid4())])
    joined = "\n".join(plans)
    assert "ix_raw_objects_session_commit" in joined, joined
    assert "ix_raw_objects_session_sealed" in joined, joined
    assert "TEMP B-TREE" not in joined, joined
