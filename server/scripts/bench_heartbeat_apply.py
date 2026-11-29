"""Time one machine heartbeat's writer hold against a production-shaped catalog.

Usage (from server/):

    uv run --extra dev python scripts/bench_heartbeat_apply.py [--readers 4] [--rounds 40]

The catalog is a temp file seeded the way david010 looked on 2026-11-29: ten fact
families at their 2,048-head ceiling with ~12 receipts per candidate, and one
machine whose heartbeat carries a cinder-sized evidence batch (69 control facts
from a hook scan, 104 continuation contracts, 8 sequenced activity facts) plus
three managed leases.

Three heartbeat shapes are timed, each with and without in-process readers
competing for the GIL the way catalogd's interactive and projector lanes do:

- ``noop``: the same evidence again. Every fact is a duplicate; nothing changes.
- ``renew``: control facts re-observed a minute later (only observed_at moves),
  continuation inside its half-window (coalesced). The production steady state.
- ``small``: a two-fact heartbeat, the hook-coalesced shape cube-ws sends ~1/s.

It prints p50/p95/max of the whole ``apply_machine_heartbeat`` call, and of the
reducer's prior-state read and SQL statement count, so a change can say which
part it moved.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import statistics
import sys
import tempfile
import threading
import time
from contextlib import contextmanager
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from uuid import NAMESPACE_URL
from uuid import uuid5

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")
os.environ.setdefault("CATALOGD_STAGE_SLOW_MS", "1000000")
os.environ.setdefault("CATALOGD_REDUCER_SLOW_MS", "1000000")

from sqlalchemy import event  # noqa: E402
from sqlalchemy import insert  # noqa: E402
from sqlalchemy import text  # noqa: E402

from zerg.catalogd import server as catalog_server  # noqa: E402
from zerg.catalogd import store as catalog_store  # noqa: E402
from zerg.catalogd.models import FactHead  # noqa: E402
from zerg.catalogd.models import FactReceipt  # noqa: E402
from zerg.catalogd.read_deadline import ReadDeadline  # noqa: E402
from zerg.catalogd.read_deadline import bound_read_deadline  # noqa: E402
from zerg.catalogd.schema import create_catalog_engine  # noqa: E402
from zerg.catalogd.schema import initialize_catalog_schema  # noqa: E402
from zerg.catalogd.store import CatalogStore  # noqa: E402
from zerg.machine_evidence import canonical_evidence_hash  # noqa: E402
from zerg.machine_evidence import canonical_value_json  # noqa: E402

DEVICE = "bench-mac"
BASE = datetime(2026, 11, 29, 20, 0, 0, tzinfo=UTC)
FAMILIES_AT_CAP = ("activity", "continuation", "control", "delegation_lifecycle", "process", "run", "transcript")
HEADS_PER_FAMILY = 2048
RECEIPTS_PER_CANDIDATE = 12


def _uuid(label: str) -> str:
    return str(uuid5(NAMESPACE_URL, label))


def _sha(label: str) -> str:
    return hashlib.sha256(label.encode()).hexdigest()


def _iso(at: datetime) -> str:
    return at.isoformat().replace("+00:00", "Z")


def _control_fact(index: int, observed_at: datetime) -> tuple[dict, dict]:
    connection_id = _uuid(f"conn-{index}")
    generation = _uuid(f"gen-{index}")
    value = {
        "authority_class": "provider_control",
        "bridge_status": "unavailable",
        "connection_id": connection_id,
        "granted_operations": [],
        "lease_generation": generation,
        "lease_ttl_ms": 900000,
        "observed_at": _iso(observed_at),
        "ownership": "managed",
        "provider": "antigravity",
        "provider_session_id": _uuid(f"psid-{index}"),
        "run_id": _uuid(f"run-{index}"),
        "session_id": _uuid(f"session-{index}"),
        "source": "antigravity_hook_scan",
        "state": "detached",
    }
    identity = {
        "fact_family": "control",
        "subject_key": f"connection:{connection_id}:{generation}",
        "source": "antigravity_hook_scan",
        "source_epoch": None,
        "source_seq": None,
        "sequenced": False,
        "dedupe_key": _sha(f"control-{index}-{_iso(observed_at)}"),
    }
    return value, identity


def _continuation_fact(index: int, observed_at: datetime) -> tuple[dict, dict]:
    session_id = _uuid(f"cont-session-{index}")
    value = {
        "authority_class": "retained_launch_contract",
        "contract_state": "valid",
        "cwd": "/Users/bench/git/project",
        "observed_at": _iso(observed_at),
        "provider": "claude",
        "provider_session_id": _uuid(f"cont-psid-{index}"),
        "raw_locator": f"claude/{session_id}",
        "session_id": session_id,
        "source": "managed_resume_contract_scan",
        "valid_until": _iso(observed_at + timedelta(minutes=20)),
    }
    identity = {
        "fact_family": "continuation",
        "subject_key": f"resume:{session_id}",
        "source": "managed_resume_contract_scan",
        "source_epoch": _sha(f"cont-epoch-{index}"),
        "source_seq": None,
        "sequenced": False,
        "dedupe_key": _sha(f"cont-{index}-{_iso(observed_at)}"),
    }
    return value, identity


def _activity_fact(index: int, seq: int, observed_at: datetime) -> tuple[dict, dict]:
    run_id = _uuid(f"act-run-{index}")
    value = {
        "authority_class": "provider_runtime",
        "provider": "claude",
        "session_id": _uuid(f"act-session-{index}"),
        "run_id": run_id,
        "kind": "idle",
        "raw_kind": "idle",
        "source": "claude_hook",
        "observed_at": _iso(observed_at),
        "valid_until": _iso(observed_at + timedelta(minutes=2)),
    }
    identity = {
        "fact_family": "activity",
        "subject_key": f"run:{run_id}",
        "source": "claude_hook",
        "source_epoch": run_id,
        "source_seq": seq,
        "sequenced": True,
        "dedupe_key": _sha(f"act-{index}-{seq}"),
    }
    return value, identity


def _evidence(rows: list[tuple[dict, dict]]) -> dict:
    families: dict[str, list[dict]] = {}
    identities = []
    for value, identity in rows:
        family = identity["fact_family"]
        bucket = families.setdefault(family, [])
        identities.append({**identity, "fact_index": len(bucket), "evidence_hash": canonical_evidence_hash(value)})
        bucket.append(value)
    return {"schema_version": 3, **families, "identities": identities}


def cinder_evidence(*, control_at: datetime, continuation_at: datetime, activity_seq: int = 1) -> dict:
    rows = [_control_fact(index, control_at) for index in range(69)]
    rows += [_continuation_fact(index, continuation_at) for index in range(104)]
    rows += [_activity_fact(index, activity_seq, continuation_at) for index in range(8)]
    return _evidence(rows)


def small_evidence(*, seq: int, at: datetime) -> dict:
    return _evidence([_activity_fact(1000 + index, seq, at) for index in range(2)])


def _heartbeat(received_at: datetime) -> dict:
    raw = {
        "device_id": DEVICE,
        "received_at": received_at.isoformat(),
        "version": "0.1.83-bench",
        "last_ship_at": None,
        "last_ship_attempt_at": None,
        "last_ship_result": "ok",
        "last_ship_latency_ms": 12,
        "last_ship_http_status": 200,
        "spool_pending": 0,
        "spool_dead": 0,
        "parse_errors_1h": 0,
        "consecutive_failures": 0,
        "ship_attempts_1h": 2,
        "ship_successes_1h": 2,
        "ship_rate_limited_1h": 0,
        "ship_server_errors_1h": 0,
        "ship_payload_rejections_1h": 0,
        "ship_payload_too_large_1h": 0,
        "ship_retryable_client_errors_1h": 0,
        "ship_connect_errors_1h": 0,
        "ship_latency_p50_ms_1h": 10,
        "ship_latency_p95_ms_1h": 20,
        "disk_free_bytes": 1_000_000,
        "is_offline": 0,
        "raw_json": json.dumps({"filler": "x" * 9000}),
        "sessions_digest": "a" * 64,
        "sessions_sequence": 9,
    }
    raw = {key: value for key, value in raw.items() if key in catalog_server._HEARTBEAT_FIELDS}
    return catalog_server._validate_heartbeat_stamp(raw)


def _leases(observed_at: datetime) -> list[dict]:
    return [
        catalog_server._validate_managed_lease(
            {
                "session_id": _uuid(f"lease-{index}"),
                "provider": "claude",
                "machine_id": DEVICE,
                "sequence": 4,
                "state": "attached",
                "bridge_status": "ready",
                "thread_subscription_status": "subscribed",
                "observed_at": observed_at.isoformat(),
                "lease_ttl_ms": 900_000,
            }
        )
        for index in range(3)
    ]


def seed_families(engine) -> None:
    """Fill every family to its ceiling with ~12 receipts per candidate."""

    heads = FactHead.__table__
    receipts = FactReceipt.__table__
    with engine.begin() as connection:
        for family in FAMILIES_AT_CAP:
            head_rows = []
            receipt_rows = []
            for index in range(HEADS_PER_FAMILY):
                subject = f"filler:{family}:{index}"
                value = {"filler": index, "observed_at": _iso(BASE - timedelta(hours=2))}
                head_rows.append(
                    {
                        "family": family,
                        "subject_key": subject,
                        "source": "filler",
                        "source_epoch": "",
                        "session_id": _uuid(f"filler-session-{family}-{index}"),
                        "ordering_mode": "observed_at",
                        "source_seq": None,
                        "evidence_hash": _sha(f"{family}-{index}"),
                        "observed_at": BASE - timedelta(hours=2),
                        "valid_until": None,
                        "value_json": canonical_value_json(value) + " " * 400,
                        "raw_locator": None,
                        "updated_commit_seq": 1,
                        "received_at": BASE - timedelta(hours=2),
                    }
                )
                for receipt in range(RECEIPTS_PER_CANDIDATE):
                    at = BASE - timedelta(hours=2, minutes=receipt)
                    receipt_rows.append(
                        {
                            "family": family,
                            "subject_key": subject,
                            "source": "filler",
                            "source_epoch": "",
                            "position_key": f"time:{at.isoformat(timespec='microseconds')}",
                            "source_seq": None,
                            "dedupe_key": _sha(f"{family}-{index}-{receipt}"),
                            "evidence_hash": _sha(f"{family}-{index}-{receipt}"),
                            "received_at": at,
                            "commit_seq": 1,
                        }
                    )
            connection.execute(insert(heads), head_rows)
            connection.execute(insert(receipts), receipt_rows)


STAGES: dict[str, list[dict[str, float]]] = {}


def _record_stages(timer) -> None:
    STAGES.setdefault(timer._label, []).append(dict(timer._stages))


catalog_store._StageTimer.log_if_slow = _record_stages


def _stage_summary(label: str, first: int) -> str:
    rows = STAGES.get(label, [])[first:]
    if not rows:
        return ""
    names = sorted({name for row in rows for name in row}, key=lambda name: -statistics.median(row.get(name, 0.0) for row in rows))
    return " ".join(f"{name}={statistics.median(row.get(name, 0.0) for row in rows):.1f}" for name in names[:7])


class StatementCounter:
    def __init__(self, engine) -> None:
        self.count = 0
        self.rows = 0
        self._thread = threading.get_ident()
        event.listen(engine, "after_cursor_execute", self._after)

    def _after(self, conn, cursor, statement, parameters, context, executemany) -> None:
        if threading.get_ident() == self._thread:
            self.count += 1


@contextmanager
def background_readers(engine, count: int):
    """In-process readers materializing rows in Python, as catalogd's read lanes do."""

    stop = threading.Event()

    def read_loop() -> None:
        deadline = ReadDeadline(time.monotonic_ns() + 3_600 * 1_000_000_000)
        with bound_read_deadline(deadline):
            while not stop.is_set():
                with engine.connect() as connection:
                    rows = connection.execute(
                        text(
                            "SELECT family, subject_key, value_json, observed_at FROM fact_heads ORDER BY updated_commit_seq DESC LIMIT 600"
                        )
                    ).all()
                    for row in rows:
                        json.loads(row[2])

    threads = [threading.Thread(target=read_loop, daemon=True) for _ in range(count)]
    for thread in threads:
        thread.start()
    try:
        yield
    finally:
        stop.set()
        for thread in threads:
            thread.join()


def _summary(samples: list[float]) -> str:
    ordered = sorted(samples)
    p95 = ordered[min(len(ordered) - 1, int(round(0.95 * (len(ordered) - 1))))]
    return f"p50={statistics.median(ordered):7.1f}ms p95={p95:7.1f}ms max={ordered[-1]:7.1f}ms"


def run(*, readers: int, rounds: int, root: Path) -> dict[str, dict[str, list[float]]]:
    engine = create_catalog_engine(str(root / "bench.db"))
    initialize_catalog_schema(engine)
    seed_families(engine)
    store = CatalogStore(engine)
    counter = StatementCounter(engine)
    clock = BASE

    def apply(evidence: dict) -> tuple[float, int, dict]:
        nonlocal clock
        clock += timedelta(seconds=1)
        heartbeat = _heartbeat(clock)
        leases = _leases(clock)
        # catalogd validates evidence on another thread before queueing the
        # write (server._apply_machine_heartbeat), so the writer's hold starts
        # after it. A tree without that split extracts inside the call.
        extra = {}
        if hasattr(catalog_store, "prepare_heartbeat_evidence"):
            extra["prepared_evidence"] = catalog_store.prepare_heartbeat_evidence(evidence)
        counter.count = 0
        started = time.perf_counter()
        result = store.apply_machine_heartbeat(
            heartbeat=heartbeat,
            managed_leases=leases,
            managed_leases_present=True,
            owner_id=None,
            machine_evidence=evidence,
            **extra,
        )
        return (time.perf_counter() - started) * 1000.0, counter.count, result

    # Warm: the first full heartbeat writes every head, then a renewal round
    # builds receipt history for the control candidates.
    control_at = BASE
    continuation_at = BASE
    for _ in range(RECEIPTS_PER_CANDIDATE):
        control_at += timedelta(minutes=1)
        apply(cinder_evidence(control_at=control_at, continuation_at=continuation_at))

    results: dict[str, dict[str, list[float]]] = {}
    small_seq = 1
    for label, contention in (("idle", 0), (f"{readers}-readers", readers)):
        with background_readers(engine, contention):
            time.sleep(0.2 if contention else 0)
            for shape in ("noop", "renew", "small"):
                samples: list[float] = []
                statements: list[float] = []
                outer_mark = len(STAGES.get("apply_machine_heartbeat", []))
                reducer_mark = len(STAGES.get("shadow_reducer", []))
                for _ in range(rounds):
                    if shape == "noop":
                        elapsed, count, result = apply(cinder_evidence(control_at=control_at, continuation_at=continuation_at))
                        assert result["shadow_reducer"]["changed_heads"] == 0, result["shadow_reducer"]
                    elif shape == "renew":
                        control_at += timedelta(minutes=1)
                        elapsed, count, result = apply(cinder_evidence(control_at=control_at, continuation_at=continuation_at))
                        assert result["shadow_reducer"]["changed_heads"] == 69, result["shadow_reducer"]
                    else:
                        small_seq += 1
                        elapsed, count, result = apply(small_evidence(seq=small_seq, at=clock))
                        assert result["shadow_reducer"]["changed_heads"] == 2, result["shadow_reducer"]
                    samples.append(elapsed)
                    statements.append(count)
                results.setdefault(label, {})[shape] = samples
                print(f"{label:>10} {shape:>6}: {_summary(samples)} statements={statistics.median(statements):.0f}", flush=True)
                print(f"{'':>18} stages p50 ms: {_stage_summary('apply_machine_heartbeat', outer_mark)}", flush=True)
                print(f"{'':>18} reducer p50 ms: {_stage_summary('shadow_reducer', reducer_mark)}", flush=True)
    engine.dispose()
    return results


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--readers", type=int, default=4)
    parser.add_argument("--rounds", type=int, default=40)
    args = parser.parse_args()
    with tempfile.TemporaryDirectory(prefix="bench-heartbeat-") as directory:
        run(readers=args.readers, rounds=args.rounds, root=Path(directory))
    return 0


if __name__ == "__main__":
    sys.exit(main())
