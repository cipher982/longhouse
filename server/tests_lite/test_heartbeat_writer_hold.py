"""A heartbeat holds catalogd's single writer for what it changes, not what it restates.

Every heartbeat restates the machine's evidence: a hook scan re-reports ~70
control facts a minute whether or not anything moved. On david010 that cost a
130 ms writer hold at p50 (p99 652 ms), mostly in per-fact statements and in
reading each candidate's full receipt history, stretched by catalogd's reader
threads holding the GIL. These pin the shapes that made it cheap:
``scripts/bench_heartbeat_apply.py`` has the timings.
"""

from __future__ import annotations

import hashlib
import os
import threading
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import NAMESPACE_URL
from uuid import uuid5

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from sqlalchemy import event
from sqlalchemy import select

import zerg.catalogd.fact_reducer as fact_reducer
import zerg.catalogd.store as catalog_store
from zerg.catalogd import server as catalog_server
from zerg.catalogd.fact_reducer import ReducerFact
from zerg.catalogd.fact_reducer import reduce_fact_batch_setwise
from zerg.catalogd.models import FactHead
from zerg.catalogd.models import FactReceipt
from zerg.catalogd.schema import create_catalog_engine
from zerg.catalogd.schema import initialize_catalog_schema
from zerg.catalogd.store import CatalogStore
from zerg.machine_evidence import canonical_evidence_hash

NOW = datetime(2026, 11, 29, 20, 0, tzinfo=UTC)


def _uuid(label: str) -> str:
    return str(uuid5(NAMESPACE_URL, label))


def _control_evidence(count: int, *, observed_at: datetime) -> dict:
    """``count`` hook-scan control facts, the shape cinder restates every minute."""

    facts = []
    identities = []
    for index in range(count):
        connection_id = _uuid(f"conn-{index}")
        generation = _uuid(f"gen-{index}")
        value = {
            "authority_class": "provider_control",
            "bridge_status": "unavailable",
            "connection_id": connection_id,
            "granted_operations": [],
            "lease_generation": generation,
            "lease_ttl_ms": 900000,
            "observed_at": observed_at.isoformat(),
            "ownership": "managed",
            "provider": "antigravity",
            "run_id": _uuid(f"run-{index}"),
            "session_id": _uuid(f"session-{index}"),
            "source": "antigravity_hook_scan",
            "state": "detached",
        }
        identities.append(
            {
                "fact_family": "control",
                "fact_index": index,
                "subject_key": f"connection:{connection_id}:{generation}",
                "source": "antigravity_hook_scan",
                "source_epoch": None,
                "source_seq": None,
                "sequenced": False,
                "dedupe_key": hashlib.sha256(f"control-{index}-{observed_at.isoformat()}".encode()).hexdigest(),
                "evidence_hash": canonical_evidence_hash(value),
            }
        )
        facts.append(value)
    return {"schema_version": 3, "control": facts, "identities": identities}


def _heartbeat(received_at: datetime) -> dict:
    raw = {field: 0 for field in catalog_server._HEARTBEAT_FIELDS}
    raw.update(
        {
            "device_id": "cinder",
            "received_at": received_at.isoformat(),
            "version": "engine-test",
            "last_ship_at": None,
            "last_ship_attempt_at": None,
            "last_ship_result": "ok",
            "last_ship_latency_ms": None,
            "last_ship_http_status": None,
            "ship_latency_p50_ms_1h": None,
            "ship_latency_p95_ms_1h": None,
            "raw_json": "{}",
            "sessions_digest": "a" * 64,
            "sessions_sequence": 1,
        }
    )
    return catalog_server._validate_heartbeat_stamp(raw)


class _Statements:
    def __init__(self, engine) -> None:
        self.statements: list[str] = []
        self._thread = threading.get_ident()
        event.listen(engine, "before_cursor_execute", self._record)

    def _record(self, _conn, _cursor, statement, _parameters, _context, _executemany) -> None:
        if threading.get_ident() == self._thread:
            self.statements.append(statement)


def _restating_heartbeat_statements(tmp_path, control_facts: int) -> list[str]:
    engine = create_catalog_engine(tmp_path / f"catalog-{control_facts}.db")
    initialize_catalog_schema(engine)
    store = CatalogStore(engine)
    evidence = _control_evidence(control_facts, observed_at=NOW)
    first = store.apply_machine_heartbeat(
        heartbeat=_heartbeat(NOW),
        managed_leases=[],
        managed_leases_present=True,
        owner_id=None,
        machine_evidence=evidence,
    )
    assert first["shadow_reducer"]["changed_heads"] == control_facts
    counter = _Statements(engine)
    again = store.apply_machine_heartbeat(
        heartbeat=_heartbeat(NOW + timedelta(seconds=5)),
        managed_leases=[],
        managed_leases_present=True,
        owner_id=None,
        machine_evidence=evidence,
    )
    engine.dispose()
    assert again["shadow_reducer"]["changed_heads"] == 0
    assert again["shadow_reducer"]["duplicates"] == control_facts
    return counter.statements


def test_restated_evidence_costs_the_same_statements_whatever_its_size(tmp_path):
    """Binding control identities used to issue one SELECT per control fact."""

    few = _restating_heartbeat_statements(tmp_path, 3)
    many = _restating_heartbeat_statements(tmp_path, 60)

    assert len(many) == len(few), "a heartbeat's statement count must not grow with the facts it restates"
    assert sum("live_session_connections" in statement for statement in many) == 1


def test_duplicate_batch_reads_only_the_receipts_its_facts_name(tmp_path, monkeypatch):
    """A candidate's retained history is not read to decide that nothing changed."""

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)

    def fact(seq: int) -> ReducerFact:
        value = {"payload": f"v{seq}", "session_id": "session-1"}
        return ReducerFact(
            family="activity",
            subject_key="run:one",
            source="phase_ledger",
            source_epoch="epoch-1",
            source_seq=seq,
            dedupe_key=hashlib.sha256(f"dedupe-{seq}".encode()).hexdigest(),
            evidence_hash=canonical_evidence_hash(value),
            value=value,
            observed_at=NOW,
            session_id="session-1",
        )

    packed: list[int] = []
    original = fact_reducer._read_packed

    def counting_read_packed(connection, sql, probes):
        rows = original(connection, sql, probes)
        packed.append(len(rows))
        return rows

    with engine.begin() as connection:
        for seq in range(1, 17):
            reduce_fact_batch_setwise(connection, [fact(seq)], received_at=NOW + timedelta(seconds=seq))
        assert connection.execute(select(FactReceipt.id)).all().__len__() == 16
        monkeypatch.setattr(fact_reducer, "_read_packed", counting_read_packed)
        result = reduce_fact_batch_setwise(connection, [fact(16)], received_at=NOW + timedelta(minutes=1))
    engine.dispose()

    assert result.duplicates == 1 and result.changed_heads == 0
    receipts_read, heads_read, conflicts_read = packed
    assert receipts_read == 1, "only the receipt sharing the fact's dedupe key and position is read"
    assert heads_read == 1
    assert conflicts_read == 0


def test_packed_head_reads_match_what_sqlalchemy_returns(tmp_path):
    """The packed reads return the rows a SQLAlchemy select would, with the same types."""

    engine = create_catalog_engine(tmp_path / "catalog.db")
    initialize_catalog_schema(engine)
    heads = FactHead.__table__
    rows = [
        {
            "family": "control",
            "subject_key": f"connection:{index}",
            "source": "scan",
            "source_epoch": "" if index % 2 else "epoch-é",
            "session_id": None if index % 3 == 0 else f"session-{index}",
            "ordering_mode": "observed_at" if index % 2 else "sequenced",
            "source_seq": None if index % 2 else 2**62 + index,
            "evidence_hash": "e" * 64,
            "observed_at": None if index == 4 else NOW + timedelta(microseconds=index * 7),
            "valid_until": None,
            "value_json": '{"nested":{"quote":"\\"","list":[1,2]},"text":"naïve ✓"}',
            "raw_locator": None,
            "updated_commit_seq": index,
            "received_at": NOW,
        }
        for index in range(7)
    ]
    candidates = sorted((row["family"], row["subject_key"], row["source"], row["source_epoch"]) for row in rows)
    candidates.append(("control", "connection:absent", "scan", ""))
    key_columns = (heads.c.family, heads.c.subject_key, heads.c.source, heads.c.source_epoch)
    with engine.begin() as connection:
        connection.execute(heads.insert(), rows)
        positions = sorted(fact_reducer._read_head_positions(connection, candidates))
        values = sorted(fact_reducer._read_head_values(connection, candidates), key=lambda row: row[:4])
        expected_positions = sorted(
            tuple(row)
            for row in connection.execute(
                select(*key_columns, heads.c.ordering_mode, heads.c.source_seq, heads.c.evidence_hash, heads.c.observed_at)
            )
        )
        expected_values = sorted(
            (
                tuple(row)
                for row in connection.execute(select(*key_columns, heads.c.ordering_mode, heads.c.observed_at, heads.c.value_json))
            ),
            key=lambda row: row[:4],
        )
        assert fact_reducer._read_head_positions(connection, [("control", "connection:absent", "scan", "")]) == []
    engine.dispose()

    assert positions == expected_positions
    assert values == expected_values
    for packed_row, plain_row in zip(positions, expected_positions, strict=True):
        assert [type(value) for value in packed_row] == [type(value) for value in plain_row]


def test_prepared_evidence_applies_exactly_like_inline_evidence(tmp_path):
    """catalogd validates evidence off the writer; the writer's result must not change."""

    results = []
    for name, prepare in (("inline", False), ("prepared", True)):
        engine = create_catalog_engine(tmp_path / f"{name}.db")
        initialize_catalog_schema(engine)
        store = CatalogStore(engine)
        for offset, evidence in enumerate(
            (
                _control_evidence(4, observed_at=NOW),
                _control_evidence(4, observed_at=NOW + timedelta(minutes=1)),
                {**_control_evidence(1, observed_at=NOW), "identities": [{"fact_family": "control", "fact_index": 7}]},
                None,
            )
        ):
            extra = {"prepared_evidence": catalog_store.prepare_heartbeat_evidence(evidence)} if prepare else {}
            result = store.apply_machine_heartbeat(
                heartbeat=_heartbeat(NOW + timedelta(seconds=offset)),
                managed_leases=[],
                managed_leases_present=True,
                owner_id=None,
                machine_evidence=evidence,
                **extra,
            )
            results.append((name, offset, result["shadow_reducer"], result["commit_seq"]))
        engine.dispose()

    inline = [row[1:] for row in results if row[0] == "inline"]
    prepared = [row[1:] for row in results if row[0] == "prepared"]
    assert prepared == inline
    assert inline[2][1] == {"status": "failed", "reason": "invalid_evidence"}
    assert inline[3][1] == {"status": "no_evidence"}
