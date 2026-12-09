"""Self-scraper: Prometheus histograms -> per-minute bucket deltas in ``speed.db``.

The in-process ``prometheus_client`` registry is the only write API. Once a
minute this module reads every histogram in the registry, subtracts what it
read last time, and writes the per-bucket deltas for each (metric, labels)
that moved. Deltas merge by addition, so any window's percentiles come back
from a ``SUM`` over minutes (``zerg.speed.query``).

- Own ``sqlite3`` connection in WAL mode: never catalogd, never a request path.
- Restart-safe: in-process counters start at zero with the process, so the
  first scrape after start is a true delta. External counters (catalogd's
  writer histograms, which outlive a server restart) are a baseline on first
  sight and reset when catalogd's boot id changes. A counter that goes down is
  a reset either way. Each row carries the process ``start_id``.
- Exemplars: ``observe(..., exemplar=(ref_kind, ref_id))`` keeps the five
  slowest per metric+labels in memory and they are written with the minute.
- Compaction: once an hour is more than an hour old its minute rows are
  merged into one row per series (``span`` 3600, ``minutes`` = how many of its
  minutes had rows) and its exemplars cut to the five slowest per series. Measured before this existed: 80 moving series
  wrote 120 MB a week and a 7-day read took 8.7 s; the 1 h window still reads
  minutes only. A 24 h or 7 d window starts on an hour boundary.
- Retention: 14 days, pruned on every flush.
"""

from __future__ import annotations

import asyncio
import heapq
import json
import logging
import math
import sqlite3
import threading
import time
import uuid
from collections import OrderedDict
from collections import deque
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from typing import Iterable
from typing import Mapping

logger = logging.getLogger(__name__)

RETENTION_SECONDS = 14 * 24 * 3600
HOUR_SECONDS = 3600
# Hours compacted per flush, so a long-idle ledger catches up in small steps.
COMPACT_HOURS_PER_FLUSH = 6
SCRAPE_INTERVAL_SECONDS = 60
EXEMPLARS_PER_SERIES = 5
INF = "+Inf"

# Families scraped from another process: a baseline on first sight.
EXTERNAL_FAMILIES = frozenset({"catalog_writer_queue_wait_seconds", "catalog_writer_exec_seconds", "catalog_writer_label_exec_seconds"})


def labels_key(labels: Mapping[str, str] | None) -> str:
    return json.dumps(dict(sorted((labels or {}).items())), separators=(",", ":"))


# ---------------------------------------------------------------------------
# Exemplars
# ---------------------------------------------------------------------------

_exemplar_lock = threading.Lock()
# (metric, labels_key) -> min-heap of (seconds, ref_kind, ref_id), at most five.
_exemplars: dict[tuple[str, str], list[tuple[float, str, str]]] = {}


def _record_exemplar(metric: str, labels: Mapping[str, str] | None, seconds: float, ref_kind: str, ref_id: str) -> None:
    key = (metric, labels_key(labels))
    item = (seconds, ref_kind[:32], ref_id[:128])
    with _exemplar_lock:
        heap = _exemplars.setdefault(key, [])
        if len(heap) < EXEMPLARS_PER_SERIES:
            heapq.heappush(heap, item)
        elif seconds > heap[0][0]:
            heapq.heapreplace(heap, item)


def take_exemplars() -> dict[tuple[str, str], list[tuple[float, str, str]]]:
    global _exemplars
    with _exemplar_lock:
        taken, _exemplars = _exemplars, {}
    return taken


def observe(
    histogram: Any,
    seconds: float,
    labels: Mapping[str, str] | None = None,
    *,
    exemplar: tuple[str, str | None] | None = None,
) -> None:
    """Observe ``seconds`` on ``histogram`` and keep it as an exemplar if it is among the slowest."""

    child = histogram.labels(**labels) if labels else histogram
    child.observe(seconds)
    if exemplar is not None and exemplar[1]:
        name = getattr(histogram, "_name", None)
        if name:
            _record_exemplar(name, labels, seconds, exemplar[0], str(exemplar[1]))


# ---------------------------------------------------------------------------
# Per-session push ring (session-realtime-trace's served hop)
# ---------------------------------------------------------------------------

PUSH_RING_PER_SESSION = 20
PUSH_RING_SESSIONS = 512
_push_lock = threading.Lock()
_pushes: OrderedDict[str, deque[dict[str, Any]]] = OrderedDict()


def record_session_push(session_id: str, stream: str, seconds: float, *, published_at_ms: int | None) -> None:
    entry = {
        "stream": stream,
        "push_ms": round(seconds * 1000.0, 1),
        "published_at_ms": published_at_ms or None,
        "written_at_ms": int(time.time() * 1000),
    }
    with _push_lock:
        ring = _pushes.get(session_id)
        if ring is None:
            ring = deque(maxlen=PUSH_RING_PER_SESSION)
            _pushes[session_id] = ring
            while len(_pushes) > PUSH_RING_SESSIONS:
                _pushes.popitem(last=False)
        else:
            _pushes.move_to_end(session_id)
        ring.append(entry)


def session_pushes(session_id: str) -> list[dict[str, Any]]:
    with _push_lock:
        return list(_pushes.get(session_id, ()))


Published = tuple[float, int]  # (monotonic, wall ms) of a pubsub publish


def earliest_publish(messages: Iterable[Any], current: Published | None = None) -> Published | None:
    """The oldest publish stamp among ``messages`` and ``current``.

    Messages without a stamp (hand-built in tests) are ignored.
    """

    earliest = current
    for message in messages:
        published_at = getattr(message, "published_at", 0.0) or 0.0
        if published_at > 0 and (earliest is None or published_at < earliest[0]):
            earliest = (published_at, int(getattr(message, "published_at_ms", 0) or 0))
    return earliest


def observe_push(
    stream: str,
    published: Published | None,
    *,
    session_id: str | None,
    subscribed_at: float | None = None,
) -> None:
    """Time publish -> SSE write for one frame, from the earliest wake behind it.

    Call it once the frame has been handed to the response, that is after the
    generator's ``yield`` resumes: sse-starlette sends each frame before it
    asks for the next one.

    ``subscribed_at`` is the monotonic time the stream subscribed. A wake
    published before it is a replay from the topic buffer on reconnect: its
    age is how long the client was away (a phone in the background for five
    minutes replayed 290 s "pushes" on david010), not push latency, so it is
    not timed.
    """

    if published is None:
        return
    if subscribed_at is not None and published[0] < subscribed_at:
        return
    from zerg.metrics import stream_push_seconds

    seconds = max(0.0, time.monotonic() - published[0])
    observe(stream_push_seconds, seconds, {"stream": stream}, exemplar=("session", session_id))
    if session_id:
        record_session_push(session_id, stream, seconds, published_at_ms=published[1])


# ---------------------------------------------------------------------------
# Storage
# ---------------------------------------------------------------------------

_SCHEMA = """
CREATE TABLE IF NOT EXISTS speed_minute (
    minute INTEGER NOT NULL,
    start_id TEXT NOT NULL,
    metric TEXT NOT NULL,
    labels TEXT NOT NULL,
    buckets TEXT NOT NULL,
    count INTEGER NOT NULL,
    sum REAL NOT NULL,
    span INTEGER NOT NULL DEFAULT 60,
    minutes INTEGER
);
CREATE INDEX IF NOT EXISTS speed_minute_metric_minute ON speed_minute (metric, minute);
CREATE INDEX IF NOT EXISTS speed_minute_minute ON speed_minute (minute);
CREATE TABLE IF NOT EXISTS speed_exemplar (
    minute INTEGER NOT NULL,
    metric TEXT NOT NULL,
    labels TEXT NOT NULL,
    value_ms REAL NOT NULL,
    ref_kind TEXT NOT NULL,
    ref_id TEXT NOT NULL
);
CREATE INDEX IF NOT EXISTS speed_exemplar_minute ON speed_exemplar (minute);
CREATE TABLE IF NOT EXISTS writer_after_open (
    opened_at REAL NOT NULL,
    catalogd_boot_id TEXT NOT NULL,
    runtime_epoch TEXT,
    commit_sha TEXT,
    window_s REAL NOT NULL,
    max_exec_ms REAL NOT NULL,
    max_label TEXT,
    held_ms REAL NOT NULL,
    writes INTEGER NOT NULL,
    holds_over_5s INTEGER NOT NULL,
    PRIMARY KEY (catalogd_boot_id, opened_at)
);
"""

AFTER_OPEN_COLUMNS = (
    "opened_at",
    "catalogd_boot_id",
    "runtime_epoch",
    "commit_sha",
    "window_s",
    "max_exec_ms",
    "max_label",
    "held_ms",
    "writes",
    "holds_over_5s",
)


@dataclass(frozen=True)
class MinuteRow:
    metric: str
    labels: str
    buckets: list[tuple[str, int]]  # (upper bound as text, non-cumulative count), nonzero only
    count: int
    sum: float


class SpeedStore:
    """``speed.db``: a sidecar the server alone opens. Safe to share across threads."""

    def __init__(self, path: Path) -> None:
        self.path = path
        path.parent.mkdir(parents=True, exist_ok=True)
        self._lock = threading.Lock()
        self._conn = sqlite3.connect(str(path), check_same_thread=False, timeout=5.0)
        self._conn.execute("PRAGMA journal_mode=WAL")
        self._conn.execute("PRAGMA synchronous=NORMAL")
        self._conn.executescript(_SCHEMA)
        columns = {row[1] for row in self._conn.execute("PRAGMA table_info(speed_minute)")}
        if "minutes" not in columns:
            # Older ledgers: rollups written before this column read as a full hour.
            self._conn.execute("ALTER TABLE speed_minute ADD COLUMN minutes INTEGER")
        self._conn.commit()

    def close(self) -> None:
        with self._lock:
            self._conn.close()

    def write_minute(
        self,
        minute: int,
        start_id: str,
        rows: list[MinuteRow],
        exemplars: Mapping[tuple[str, str], list[tuple[float, str, str]]],
        *,
        now: float,
    ) -> None:
        with self._lock, self._conn:
            self._conn.executemany(
                "INSERT INTO speed_minute (minute, start_id, metric, labels, buckets, count, sum) VALUES (?, ?, ?, ?, ?, ?, ?)",
                [
                    (minute, start_id, row.metric, row.labels, json.dumps(row.buckets, separators=(",", ":")), row.count, row.sum)
                    for row in rows
                ],
            )
            self._conn.executemany(
                "INSERT INTO speed_exemplar (minute, metric, labels, value_ms, ref_kind, ref_id) VALUES (?, ?, ?, ?, ?, ?)",
                [
                    (minute, metric, labels, round(seconds * 1000.0, 2), ref_kind, ref_id)
                    for (metric, labels), items in exemplars.items()
                    for seconds, ref_kind, ref_id in items
                ],
            )
            cutoff = int(now) - RETENTION_SECONDS
            self._conn.execute("DELETE FROM speed_minute WHERE minute < ?", (cutoff,))
            self._conn.execute("DELETE FROM speed_exemplar WHERE minute < ?", (cutoff,))

    def record_after_open(self, row: Mapping[str, Any], *, now: float) -> None:
        """One restart's writer summary for the window after admission opened; a repeat is ignored."""

        with self._lock, self._conn:
            self._conn.execute(
                f"INSERT OR IGNORE INTO writer_after_open ({', '.join(AFTER_OPEN_COLUMNS)}) "
                f"VALUES ({', '.join('?' for _ in AFTER_OPEN_COLUMNS)})",
                [row.get(column) for column in AFTER_OPEN_COLUMNS],
            )
            self._conn.execute("DELETE FROM writer_after_open WHERE opened_at < ?", (now - RETENTION_SECONDS,))

    def recent_after_open(self, *, limit: int = 100) -> list[dict[str, Any]]:
        with self._lock:
            rows = self._conn.execute(
                f"SELECT {', '.join(AFTER_OPEN_COLUMNS)} FROM writer_after_open ORDER BY opened_at DESC LIMIT ?", (limit,)
            ).fetchall()
        return [dict(zip(AFTER_OPEN_COLUMNS, row, strict=True)) for row in rows]

    def compact(self, *, now: float) -> int:
        """Merge the minute rows of each hour that ended over an hour ago into hour rows. Returns hours compacted."""

        # Hours that end at or before this stay minute-level: the 1 h window
        # never touches a compacted row.
        limit = (int(now) - HOUR_SECONDS) // HOUR_SECONDS * HOUR_SECONDS
        with self._lock:
            hours = [
                int(hour)
                for (hour,) in self._conn.execute(
                    "SELECT DISTINCT (minute / ?) * ? FROM speed_minute WHERE span = 60 AND minute < ? ORDER BY 1 LIMIT ?",
                    (HOUR_SECONDS, HOUR_SECONDS, limit - HOUR_SECONDS + 1, COMPACT_HOURS_PER_FLUSH),
                )
            ]
        for hour in hours:
            end = hour + HOUR_SECONDS
            merged = self._merged_rows("minute >= ? AND minute < ? AND span = 60", [hour, end])
            with self._lock:
                (covered,) = self._conn.execute(
                    "SELECT COUNT(DISTINCT minute) FROM speed_minute WHERE minute >= ? AND minute < ? AND span = 60", (hour, end)
                ).fetchone()
            with self._lock, self._conn:
                self._conn.execute("DELETE FROM speed_minute WHERE minute >= ? AND minute < ? AND span = 60", (hour, end))
                self._conn.executemany(
                    "INSERT INTO speed_minute (minute, start_id, metric, labels, buckets, count, sum, span, minutes) "
                    "VALUES (?, 'rollup', ?, ?, ?, ?, ?, ?, ?)",
                    [
                        (
                            hour,
                            metric,
                            labels,
                            json.dumps(sorted(buckets.items(), key=lambda item: float(item[0])), separators=(",", ":")),
                            count,
                            total,
                            HOUR_SECONDS,
                            int(covered),
                        )
                        for metric, labels, buckets, count, total in merged
                    ],
                )
                self._conn.execute(
                    """
                    DELETE FROM speed_exemplar WHERE minute >= ? AND minute < ? AND rowid NOT IN (
                        SELECT rowid FROM (
                            SELECT rowid, ROW_NUMBER() OVER (PARTITION BY metric, labels ORDER BY value_ms DESC) AS rank
                            FROM speed_exemplar WHERE minute >= ? AND minute < ?
                        ) WHERE rank <= ?
                    )
                    """,
                    (hour, end, hour, end, EXEMPLARS_PER_SERIES),
                )
        return len(hours)

    def _merged_rows(self, where: str, args: list[Any]) -> list[tuple[str, str, dict[str, int], int, float]]:
        """(metric, labels key, buckets{le: n}, count, sum) per series over the rows ``where`` selects."""

        with self._lock:
            totals = self._conn.execute(
                f"SELECT metric, labels, SUM(count), SUM(sum) FROM speed_minute WHERE {where} GROUP BY metric, labels",
                args,
            ).fetchall()
            bucket_rows = self._conn.execute(
                "SELECT metric, labels, json_extract(j.value, '$[0]') AS le, SUM(json_extract(j.value, '$[1]')) "
                f"FROM speed_minute, json_each(speed_minute.buckets) AS j WHERE {where} GROUP BY metric, labels, le",
                args,
            ).fetchall()
        buckets: dict[tuple[str, str], dict[str, int]] = {}
        for metric, labels, le, n in bucket_rows:
            buckets.setdefault((metric, labels), {})[str(le)] = int(n)
        return [
            (metric, labels, buckets.get((metric, labels), {}), int(count or 0), float(total or 0.0))
            for metric, labels, count, total in totals
        ]

    def read_merged(
        self, *, since_minute: int, metrics: Iterable[str] | None = None
    ) -> list[tuple[str, dict[str, str], dict[str, int], int, float]]:
        """(metric, labels, buckets{le: n}, count, sum) per series, summed over rows since ``since_minute``.

        The merge runs in SQLite (``json_each``), not a JSON parse per stored
        row in Python. Hour rows count when their hour starts at or after
        ``since_minute``.
        """
        where = "minute >= ?"
        args: list[Any] = [since_minute]
        if metrics is not None:
            names = sorted(set(metrics))
            where += f" AND metric IN ({','.join('?' for _ in names)})"
            args.extend(names)
        return [
            (metric, json.loads(labels), buckets, count, total) for metric, labels, buckets, count, total in self._merged_rows(where, args)
        ]

    def read_exemplars(self, *, since_minute: int, limit: int, metrics: Iterable[str] | None = None) -> list[dict[str, Any]]:
        sql = "SELECT minute, metric, labels, value_ms, ref_kind, ref_id FROM speed_exemplar WHERE minute >= ?"
        args: list[Any] = [since_minute]
        if metrics is not None:
            names = sorted(set(metrics))
            sql += f" AND metric IN ({','.join('?' for _ in names)})"
            args.extend(names)
        sql += " ORDER BY value_ms DESC LIMIT ?"
        args.append(limit)
        with self._lock:
            fetched = self._conn.execute(sql, args).fetchall()
        return [
            {"minute": minute, "metric": metric, "labels": json.loads(labels), "value_ms": value_ms, "ref_kind": ref_kind, "ref_id": ref_id}
            for minute, metric, labels, value_ms, ref_kind, ref_id in fetched
        ]

    def covered_minutes(self, *, since_minute: int = 0) -> int:
        """Minutes with any rows since ``since_minute``: a minute row is one, an hour row its ``minutes``.

        The server writes a row whenever any histogram moved, which on a live
        runtime is every minute it is up, so this is the measured span that
        rates divide by, not the requested window.
        """
        with self._lock:
            (covered,) = self._conn.execute(
                "SELECT SUM(covered) FROM ("
                " SELECT MAX(CASE WHEN span = 60 THEN 1 ELSE COALESCE(minutes, span / 60) END) AS covered"
                " FROM speed_minute WHERE minute >= ? GROUP BY minute)",
                (since_minute,),
            ).fetchone()
        return int(covered or 0)

    def extent(self) -> dict[str, Any]:
        with self._lock:
            oldest, newest = self._conn.execute("SELECT MIN(minute), MAX(minute) FROM speed_minute").fetchone()
        return {"oldest_minute": oldest, "newest_minute": newest, "minutes": self.covered_minutes()}


# ---------------------------------------------------------------------------
# Scraper
# ---------------------------------------------------------------------------


def _le_text(value: Any) -> str:
    number = float(value)
    return INF if math.isinf(number) else repr(number)


def _histogram_series(registry: Any) -> dict[tuple[str, str], tuple[list[tuple[str, float]], float, float]]:
    """(metric, labels_key) -> (cumulative buckets in bound order, count, sum)."""

    series: dict[tuple[str, str], dict[str, Any]] = {}
    for family in registry.collect():
        if family.type != "histogram":
            continue
        for sample in family.samples:
            labels = {key: value for key, value in sample.labels.items() if key != "le"}
            entry = series.setdefault((family.name, labels_key(labels)), {"buckets": [], "count": 0.0, "sum": 0.0})
            if sample.name.endswith("_bucket"):
                entry["buckets"].append((_le_text(sample.labels["le"]), float(sample.value)))
            elif sample.name.endswith("_count"):
                entry["count"] = float(sample.value)
            elif sample.name.endswith("_sum"):
                entry["sum"] = float(sample.value)
    return {key: (entry["buckets"], entry["count"], entry["sum"]) for key, entry in series.items()}


def _cumulative_to_counts(buckets: list[tuple[str, float]]) -> list[tuple[str, float]]:
    counts: list[tuple[str, float]] = []
    previous = 0.0
    for le, cumulative in buckets:
        counts.append((le, cumulative - previous))
        previous = cumulative
    return counts


class SpeedScraper:
    def __init__(self, store: SpeedStore, *, registry: Any = None, external_epoch: Any = None) -> None:
        if registry is None:
            from prometheus_client import REGISTRY

            registry = REGISTRY
        if external_epoch is None:
            from zerg.speed.catalogd_stats import catalogd_boot_id

            external_epoch = catalogd_boot_id
        self.store = store
        self.registry = registry
        self.start_id = uuid.uuid4().hex[:12]
        self._external_epoch = external_epoch
        self._seen_external_epoch: str | None = None
        self._previous: dict[tuple[str, str], tuple[dict[str, float], float, float]] = {}
        self._lock = threading.Lock()

    def deltas(self) -> list[MinuteRow]:
        """Rows for everything that moved since the previous call."""

        epoch = self._external_epoch()
        if epoch != self._seen_external_epoch:
            # First sight of catalogd's counters is a baseline: they count from
            # catalogd's start, not ours. A new boot id means they restarted.
            external_mode = "baseline" if self._seen_external_epoch is None else "reset"
            self._seen_external_epoch = epoch
        else:
            external_mode = "steady"
        rows: list[MinuteRow] = []
        for key, (cumulative, count, total) in _histogram_series(self.registry).items():
            metric, labels = key
            per_bucket = dict(_cumulative_to_counts(cumulative))
            previous = self._previous.get(key)
            self._previous[key] = (per_bucket, count, total)
            if metric in EXTERNAL_FAMILIES:
                if external_mode == "baseline":
                    continue
                if external_mode == "reset":
                    previous = None
            if previous is not None and count < previous[1]:
                previous = None  # the counter restarted
            base_buckets, base_count, base_sum = previous if previous is not None else ({}, 0.0, 0.0)
            delta_count = int(round(count - base_count))
            if delta_count <= 0:
                continue
            buckets = []
            for le, n in per_bucket.items():
                delta = int(round(n - base_buckets.get(le, 0.0)))
                if delta > 0:
                    buckets.append((le, delta))
            rows.append(MinuteRow(metric=metric, labels=labels, buckets=buckets, count=delta_count, sum=max(0.0, total - base_sum)))
        return rows

    def flush(self, *, now: float | None = None) -> int:
        """Write the deltas since the last flush (and the minute's exemplars). Returns rows written."""

        with self._lock:
            now = time.time() if now is None else now
            # A flush just after a minute boundary covers the minute that ended;
            # the shutdown flush covers the minute in progress.
            minute = int((now - 1.0) // 60) * 60
            rows = self.deltas()
            exemplars = take_exemplars()
            if rows or exemplars:
                self.store.write_minute(minute, self.start_id, rows, exemplars, now=now)
            self.store.compact(now=now)
            return len(rows)


# ---------------------------------------------------------------------------
# Process wiring
# ---------------------------------------------------------------------------

_store: SpeedStore | None = None
_scraper: SpeedScraper | None = None


def speed_db_path() -> Path | None:
    """``speed.db`` beside the live catalog (where ``search.db`` lives), or None when not file-backed."""

    from zerg.config import get_settings_unchecked
    from zerg.config import sqlite_file_path

    database_path = sqlite_file_path(get_settings_unchecked().live_database_url)
    if database_path is None:
        return None
    return database_path.expanduser().parent / "speed.db"


def get_speed_store() -> SpeedStore | None:
    return _store


def current_start_id() -> str | None:
    return _scraper.start_id if _scraper is not None else None


def start_speed_ledger(path: Path | None = None) -> SpeedScraper | None:
    global _store, _scraper
    path = path or speed_db_path()
    if path is None:
        return None
    _store = SpeedStore(path)
    _scraper = SpeedScraper(_store)
    return _scraper


_recorded_after_open: tuple[str, float] | None = None


def record_writer_after_open(snapshot: Mapping[str, Any] | None, *, now: float | None = None) -> bool:
    """Persist catalogd's ``after_open`` summary once its window is over. True when a row was written.

    catalogd reports the longest write that started in the five minutes after admission
    opened (``CatalogWriterStats``). That is per catalogd process, so it is kept here, once per
    (boot id, opened_at), for a deploy measure that reads it later through the selfcheck.
    """

    global _recorded_after_open
    store = _store
    after = ((snapshot or {}).get("writer") or {}).get("after_open")
    if store is None or not isinstance(after, dict) or not after.get("complete"):
        return False
    boot_id = str((snapshot or {}).get("runtime_boot_id") or (snapshot or {}).get("pid") or "")
    key = (boot_id, float(after.get("opened_at") or 0.0))
    if not boot_id or key == _recorded_after_open:
        return False
    from zerg.services.runtime_admission import runtime_admission

    try:
        from zerg.build_info import load

        commit = load().commit
    except Exception:  # noqa: BLE001 - an image without build identity still records the hold
        commit = None
    row = {
        **{column: after.get(column) for column in AFTER_OPEN_COLUMNS},
        "opened_at": key[1],
        "catalogd_boot_id": boot_id,
        "runtime_epoch": runtime_admission().runtime_epoch,
        "commit_sha": commit,
    }
    store.record_after_open(row, now=time.time() if now is None else now)
    _recorded_after_open = key
    return True


def writer_after_open_selfcheck(*, limit: int = 100) -> dict[str, Any]:
    """Recent restarts' post-open writer holds, newest first, plus the running process's window so far."""

    from zerg.speed.catalogd_stats import catalogd_stats

    snapshot, _at = catalogd_stats()
    current = ((snapshot or {}).get("writer") or {}).get("after_open")
    store = _store
    if store is None:
        return {"available": False, "current": current, "recent": []}
    return {"available": True, "current": current, "recent": store.recent_after_open(limit=limit)}


def stop_speed_ledger() -> None:
    """Final flush, then close. Safe when the ledger never started."""

    global _store, _scraper
    if _scraper is not None:
        try:
            _scraper.flush()
        except Exception:
            logger.exception("speed ledger: final flush failed")
    if _store is not None:
        _store.close()
    _store = None
    _scraper = None


async def run_speed_ledger_loop(scraper: SpeedScraper, *, interval_seconds: int = SCRAPE_INTERVAL_SECONDS) -> None:
    """Flush once per minute, just after the boundary. Errors are logged, never fatal."""

    from zerg.speed.catalogd_stats import refresh_catalogd_stats

    while True:
        now = time.time()
        await asyncio.sleep(interval_seconds - (now % interval_seconds) + 0.5)
        try:
            stats = await refresh_catalogd_stats()
            await asyncio.to_thread(scraper.flush)
            await asyncio.to_thread(record_writer_after_open, stats)
        except Exception:
            logger.exception("speed ledger: flush failed")
