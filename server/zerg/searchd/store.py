"""SQLite-backed derived index operations executed only inside searchd."""

from __future__ import annotations

import hashlib
import json
import logging
import os
import re
import sqlite3
import time
import unicodedata
from dataclasses import dataclass
from datetime import UTC
from datetime import datetime
from itertools import pairwise
from pathlib import Path
from typing import Any
from uuid import UUID
from uuid import uuid4

from zerg.provider_contract.provider_interaction_semantics import classify_provider_interaction
from zerg.searchd.hydration import RenderHydrator

logger = logging.getLogger(__name__)

SCHEMA_VERSION = 1
SCHEMA_GENERATION = "searchd-v7-narrow-time-keyed"
_OBJECT_SET_DOMAIN = b"longhouse-search-object-set-v1\0"
_WORKLOG_PAGE_BYTES = 700_000
_WORKLOG_EVENT_CONTENT_BYTES = 128 * 1024
_WORKLOG_TRUNCATION_MARKER = "\n\n[Longhouse worklog export truncated oversized message]"
_WORKLOG_SNAPSHOT_BYTES = 64 * 1024 * 1024
_WORKLOG_SNAPSHOT_MAX_PAGES = 200
_WORKLOG_SNAPSHOT_TTL_SECONDS = 120.0
_WORKLOG_SNAPSHOT_LIMIT = 8
_EMBEDDING_SOURCE_PAGE_BYTES = 6 * 1024 * 1024
_FTS_TOOL_OUTPUT_MAX_BYTES = 8 * 1024
_RECALL_TRUNCATION_MARKER = " …[truncated]"
_TRUTHY_ENV = frozenset({"1", "true", "yes", "on"})
_FAST_KEY_TIE_BITS = 11
_FAST_KEY_TIE_LIMIT = 1 << _FAST_KEY_TIE_BITS
_FAST_KEY_MAX_ORDER_TIME_US = 1 << 52

_NON_CONTENT_INTERACTION_KINDS = (
    "provider_notification",
    "compaction_boundary",
)
_NON_USER_INTERACTION_KINDS = (
    "local_control",
    "local_control_output",
    "conversation_boundary",
    "compaction_boundary",
    "provider_system",
    "provider_reasoning",
    "provider_notification",
)
_NON_CONTENT_SQL_LIST = ", ".join(f"'{kind}'" for kind in _NON_CONTENT_INTERACTION_KINDS)
_NON_USER_SQL_LIST = ", ".join(f"'{kind}'" for kind in _NON_USER_INTERACTION_KINDS)
_ELIGIBLE_USER_EVENT_SQL = f"e.title_eligible = 1 AND (e.interaction_kind IS NULL OR e.interaction_kind NOT IN ({_NON_USER_SQL_LIST}))"
_SEARCHABLE_INTERACTION_SQL = (
    f"(e.interaction_kind IS NULL OR e.interaction_kind NOT IN ({_NON_CONTENT_SQL_LIST})) "
    "AND (e.interaction_kind IS NULL OR e.interaction_kind NOT IN ('provider_system', 'provider_reasoning') OR e.role NOT IN ('user', 'system')) "
    f"AND (e.role != 'user' OR ({_ELIGIBLE_USER_EVENT_SQL}))"
)


# A session row with no generation is staged, not published: index_objects
# creates it with the session's first object so events can name it by integer.
# Readers of published sessions (counts, coverage, embeddings) filter on this;
# event queries need no filter because no object's generation equals ''.
_PUBLISHED = "generation_id != ''"

# An event's time is the high bits of its key, so a time needs no column.
_ORDER_TIME_SQL = f"(e.key >> {_FAST_KEY_TIE_BITS})"


# An object is a member of its session's projection from added_revision until
# removed_revision (NULL while still a member). A pass writes only the objects it
# adds or removes, and publication advances sessions.indexed_through, which is
# what makes a staged object visible to readers.
def _member_at(alias: str, revision: str) -> str:
    return f"{alias}.added_revision <= {revision} AND ({alias}.removed_revision IS NULL OR {alias}.removed_revision > {revision})"


# The join condition that keeps an event only if its object is a published
# member: the session's current generation, at its published revision. Callers
# write `events e CROSS JOIN sessions s ON ... CROSS JOIN objects o ON <this>`
# (or the same order from sessions) so every step is a primary-key lookup.
_EVENT_IS_PUBLISHED = f"o.oid = e.oid AND o.generation_id = s.generation_id AND {_member_at('o', 's.indexed_through')}"

_EVENT_COUNTS_SQL = f"""
        COALESCE(SUM(CASE WHEN e.role = 'user' AND {_ELIGIBLE_USER_EVENT_SQL}
                 THEN 1 ELSE 0 END), 0) AS user_messages,
        COALESCE(SUM(CASE WHEN e.role = 'assistant' AND e.tool_name IS NULL
                  AND (e.branch_kind IS NULL OR e.branch_kind NOT IN ('abandoned', 'reasoning'))
                 THEN 1 ELSE 0 END), 0) AS assistant_messages,
        COALESCE(SUM(CASE WHEN e.tool_name IS NOT NULL THEN 1 ELSE 0 END), 0) AS tool_calls,
        COALESCE(MAX(CASE
            WHEN e.branch_kind IS NOT NULL AND e.branch_kind NOT IN ('root', 'primary', 'abandoned', 'reasoning')
            THEN 1 ELSE 0
        END), 0) AS is_sidechain
"""

# Counts of one object's events, through the (oid, record_ordinal) index.
_OBJECT_COUNTS_SQL = f"SELECT {_EVENT_COUNTS_SQL} FROM events e WHERE e.oid = ?"

# Counts per object for a whole session's published events, for objects whose
# events were reclassified since they were counted. One pass, the same cost the
# publication aggregate used to pay every time.
_SESSION_OBJECT_COUNTS_SQL = f"""
    SELECT o.object_id AS object_id, {_EVENT_COUNTS_SQL}
    FROM objects o
    CROSS JOIN events e ON e.oid = o.oid
    WHERE o.sid = ? AND o.generation_id = ? AND {_member_at("o", "?")}
    GROUP BY o.oid
"""

_OBJECT_COUNT_COLUMNS = ("user_messages", "assistant_messages", "tool_calls", "is_sidechain")

_EXISTING_OBJECT_SQL = """
    SELECT o.oid, s.session_id, s.provider, o.generation_id, o.projection_hash, o.event_count,
           o.machine_id, o.opaque_source_id, o.source_epoch
    FROM objects o JOIN sessions s ON s.sid = o.sid
    WHERE o.object_id = ?
"""

# Ranking the whole match set costs time linear in matches, not in results: a
# term matching 2.2M rows spent 3.4s scoring rows nobody would ever see. FTS5
# walks a doclist in rowid order with early exit, and the rowid is the event's
# time-ordered key, so a reverse-rowid walk yields the most recent matches
# without touching the rest of the doclist. bm25() evaluated during that walk
# scores only the rows actually visited. A time window is a bound on the same
# rowid, so a narrow window walks only its own part of the doclist.
#
# Filters live inside the walk rather than after it. Applied afterwards they
# made narrow windows *slower* — SQLite ranked everything, then scanned for
# survivors and often could not fill the limit at all. They reach scope by
# integer key: the event's sid and oid, never a string.
#
# The walk stops at _CANDIDATE_CEILING. When it returns fewer rows than that,
# it provably saw every match and the ranking is exact; callers learn which
# happened from `ranking_scope` instead of having to guess.
#
# Snippets are built only for the rows actually returned. Building them for
# every candidate made cost scale with stored text rather than with results —
# real events carry multi-KB tool output, so snippetting a full candidate window
# cost seconds and still blew the deadline on hosted data even after the
# ranking fix. Snippetting the final page instead keeps that cost flat.
#
# CROSS JOIN pins the join order so events_fts stays the outer loop and its
# rowid-ordered scan satisfies ORDER BY directly. SQLite is otherwise free to
# reorder, and 3.51's planner does: it drives from sessions instead and adds
# USE TEMP B-TREE FOR ORDER BY, sorting the whole match set.
_SEARCH_SQL = f"""
    WITH candidates AS (
        SELECT events_fts.rowid AS search_event_id, e.sid, bm25(events_fts) AS rank
        FROM events_fts
        CROSS JOIN events e ON e.key = events_fts.rowid
        CROSS JOIN sessions s ON s.sid = e.sid
        CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
        WHERE events_fts MATCH ? AND s.owner_id = ?
          AND (? IS NULL OR COALESCE(s.device_id, o.machine_id) = ?)
          AND (? = 1 OR COALESCE(s.hidden_from_default_timeline, 0) = 0
               OR (? = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
          AND COALESCE(s.user_hidden_from_timeline, 0) = 0
          AND COALESCE(s.tombstoned, 0) = 0
          AND (? IS NULL OR s.project = ?)
          AND (? IS NULL OR s.provider = ?)
          AND (? IS NULL OR s.environment = ?)
          AND {_SEARCHABLE_INTERACTION_SQL}
          AND events_fts.rowid >= ? AND events_fts.rowid < ?
        ORDER BY events_fts.rowid DESC
        LIMIT ?
    ), session_best AS (
        SELECT search_event_id, rank,
               ROW_NUMBER() OVER (PARTITION BY sid ORDER BY rank ASC, search_event_id DESC) AS session_rank
        FROM candidates
    ), top AS (
        SELECT search_event_id, rank, (SELECT COUNT(*) FROM candidates) AS candidate_count,
               (SELECT MIN(search_event_id) FROM candidates) AS walk_floor
        FROM session_best
        WHERE session_rank = 1
        ORDER BY rank ASC, search_event_id DESC
        LIMIT ?
    )
    SELECT t.search_event_id, s.session_id, s.generation_id, o.object_id AS source_object_id,
           e.record_ordinal, e.event_id, {_ORDER_TIME_SQL} AS order_time_us,
           COALESCE(s.device_id, o.machine_id) AS device_id,
           e.role, e.tool_name,
           NULL AS content_snippet, NULL AS tool_output_snippet,
           s.project, s.provider, s.environment, s.cwd, s.git_repo, s.started_at,
           s.user_messages, s.assistant_messages, s.tool_calls, s.is_sidechain,
           s.origin_kind, s.indexed_through, s.event_count,
           t.rank AS rank, t.candidate_count AS candidate_count, t.walk_floor AS walk_floor
    FROM top t
    JOIN events e ON e.key = t.search_event_id
    JOIN sessions s ON s.sid = e.sid
    JOIN objects o ON o.oid = e.oid
    ORDER BY t.rank ASC
"""

# Contentless FTS5 indexes the walk reads postings from. A term's postings are
# split across every segment, and a newest-first walk reads part of each one.
# On a copy of david010's index (2026-12-08) events_fts held 21 segments; merged
# into one, the recall eval's cold reads per lexical search fell from 25.7 MB
# to 16.1 MB at p50 (54.0 to 43.4 at p95) and cold search time from 0.89 s to
# 0.46 s at p50 (3.09 to 1.73 at p95). searchd merges in bounded slices.
_FTS_TABLES = ("events_fts",)


def _decode_fts_structure(block: bytes) -> tuple[int, bool, int, int]:
    """Read segment count, in-progress merge flag, and leaf pages (all, largest segment) of an FTS5 structure record.

    Layout per fts5StructureDecode in SQLite's fts5_index.c: a 4-byte cookie,
    an optional V2 marker, varints for the level count, segment count and
    write counter, then per level its merge count, segment count and segments
    (3 varints each, 8 in V2).
    """

    def varint(at: int) -> tuple[int, int]:
        value = 0
        for index in range(9):
            byte = block[at]
            at += 1
            if index == 8:
                return (value << 8) | byte, at
            value = (value << 7) | (byte & 0x7F)
            if byte < 0x80:
                break
        return value, at

    v2 = block[4:8] == b"\xff\x00\x00\x01"
    at = 8 if v2 else 4
    levels, at = varint(at)
    segments, at = varint(at)
    _write_counter, at = varint(at)
    merging = False
    leaf_pages = 0
    largest = 0
    for _level in range(levels):
        level_merge, at = varint(at)
        level_segments, at = varint(at)
        merging = merging or level_merge > 0
        for _segment in range(level_segments):
            fields = []
            for _field in range(8 if v2 else 3):
                value, at = varint(at)
                fields.append(value)
            # (segid, first leaf page, last leaf page, ...): an empty segment has last < first.
            pages = max(0, fields[2] - fields[1] + 1)
            leaf_pages += pages
            largest = max(largest, pages)
    return segments, merging, leaf_pages, largest


# Most recent matching events considered before ranking. The old 50K window
# looked cheap on a synthetic 5M-row corpus, but took 4.8s for the retained
# dogfood query after a cold restart once search.db reached 19 GiB. A 10K
# walk returned the same requested page in 0.3s warm on that corpus and keeps
# broad terms honestly marked ``recent_bounded``; rare terms remain exact
# because the walk still exhausts their whole match set.
_CANDIDATE_CEILING = 10_000

# The walk runs in chunks, newest first, each resuming below the previous
# chunk's lowest rowid. A chunk returns its own top page with bm25 scores, which
# are corpus-wide, so the best page of the union is exactly the page one 10K
# walk would have ranked. Chunking only lets the walk stop on time: on david010
# (2026-12-08) a cold page cache faulted 50-60 MiB of event rows per 10K
# candidates, and random reads ran at 1-60 MB/s depending on host IO load, so a
# single walk took 1-50 s and the lane failed at the 5 s route fuse. Chunks
# start small and double, so the first page is cheap even on a cold, contended
# disk and a warm walk still finishes in a handful of statements.
#
# The page is one row per session, the session's best-ranked event. Every
# caller keeps one hit per session, and an event page let a few long sessions
# that repeat a term take most of it: on david010 (2026-12-08) the 50-row
# lexical page for an exact identifier held 5-15 sessions, and gold sessions
# that matched ranked below it.
_WALK_FIRST_CHUNK = 256
_WALK_CHUNK = 4_096
# The walk spends at most this share of the request's remaining deadline, so the
# chunk in flight and the page fetch finish before searchd's hard interrupt. A
# chunk starts only if the previous chunk's pace says it ends inside that share.
# Stopping early is reported as `recent_bounded`, the same honest label a
# saturated walk carries.
_WALK_SHARE_OF_DEADLINE = 0.5
_ROWID_CEILING = (1 << 63) - 1
_ROWID_FLOOR = -(1 << 63)


def _walk_order(row: sqlite3.Row) -> tuple[float, int]:
    return (float(row["rank"]), -int(row["search_event_id"]))


_CLEAN_RECALL_TURN_PREDICATE = f"""
       e.role IN ('user', 'assistant')
       AND e.tool_name IS NULL
       AND {_SEARCHABLE_INTERACTION_SQL}
"""

# Neighbors are ordered by key, which is time order, so each walk is a range on
# the session's (sid, key) index with no sort.
_CONTEXT_TARGET_SQL = f"""
    WITH hit AS (
        SELECT e.sid, e.key, s.generation_id, s.event_count, s.indexed_through
        FROM events e
        CROSS JOIN sessions s ON s.sid = e.sid
        CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
        WHERE e.key = ? AND s.session_id = ? AND s.generation_id = ? AND s.owner_id = ?
    )
    SELECT e.key AS search_event_id, {_ORDER_TIME_SQL} AS order_time_us, hit.event_count
    FROM hit
    CROSS JOIN events e ON e.sid = hit.sid AND e.key >= hit.key
    CROSS JOIN objects o ON o.oid = e.oid AND o.generation_id = hit.generation_id AND {_member_at("o", "hit.indexed_through")}
    WHERE {_CLEAN_RECALL_TURN_PREDICATE}
    ORDER BY e.key ASC
    LIMIT 1
"""

# Same target row, located by transcript position instead of event id. The
# semantic lane knows where an episode starts in the published ordering but not
# which searchd row that is, so it anchors on the first event at or after that
# position (the time shifted into key space). Ordering matches _CONTEXT_ROWS_SQL
# so the neighbour walk stays consistent with a lexical hit's.
_CONTEXT_TARGET_BY_POSITION_SQL = f"""
    SELECT e.key AS search_event_id, {_ORDER_TIME_SQL} AS order_time_us, s.event_count
    FROM sessions s
    CROSS JOIN events e ON e.sid = s.sid
    CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
    WHERE s.session_id = ? AND s.generation_id = ? AND s.owner_id = ?
      AND e.key >= ?
      AND {_CLEAN_RECALL_TURN_PREDICATE}
    ORDER BY e.key ASC
    LIMIT 1
"""

# Every field the clean projection reads, in the order the embeddings projector
# assembled its records. Neighbors are keyed by the single `key` column, so a
# position is one comparison. The spelled-out `t > ? OR (t = ? AND k > ?)` form
# of the old (time, event_key) pair made SQLite plan a MULTI-INDEX OR plus a temp
# B-tree sort over every later event of the session; on david010 (2026-12-08)
# one recall card took 7-11 s on a large session.
_CONTEXT_ROWS_SQL = f"""
     SELECT e.key AS search_event_id, e.event_id, o.object_id AS source_object_id, e.record_ordinal,
            {_ORDER_TIME_SQL} AS order_time_us, e.role, e.tool_name
    FROM sessions s
    CROSS JOIN events e ON e.sid = s.sid
    CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
    WHERE s.session_id = ? AND s.generation_id = ? AND s.owner_id = ?
      AND {_CLEAN_RECALL_TURN_PREDICATE}
      AND {{position_predicate}}
    ORDER BY e.key {{direction}}
    LIMIT ?
"""
_CONTEXT_BEFORE_SQL = _CONTEXT_ROWS_SQL.format(position_predicate="e.key <= ?", direction="DESC")
_CONTEXT_AFTER_SQL = _CONTEXT_ROWS_SQL.format(position_predicate="e.key > ?", direction="ASC")


class WorklogPageTooLarge(RuntimeError):
    pass


class WorklogSnapshotError(RuntimeError):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


@dataclass(slots=True)
class _WorklogSnapshot:
    owner_id: str
    window_start_us: int
    window_end_us: int
    include_test: bool
    sessions: list[dict[str, Any]]
    events: list[dict[str, Any]]
    expires_mono: float


# events_fts uses FTS5's contentless_delete=1 (45cfa8cdf/b438d9bdd,
# 2026-09-24). SQLite parses that option but rejects it before
# 3.43 with `OperationalError: unrecognized option: "contentless_delete"` --
# confirmed live on a candidate qualification host still linking Debian
# bookworm's stdlib build (3.40.1). The runtime image's pinned
# pysqlite3 build (docker/runtime.dockerfile, stage pysqlite-builder) is the
# remedy; zerg.bootstrap_sqlite aliases sqlite3 to it when present.
MIN_SQLITE_VERSION = (3, 43, 0)


class SearchdSqliteTooOld(RuntimeError):
    """The process's sqlite3 predates the version searchd's schema requires."""


def check_sqlite_version() -> tuple[bool, str]:
    """Return (is_compatible, version_str) against MIN_SQLITE_VERSION."""

    version_str = sqlite3.sqlite_version
    version_tuple = tuple(int(part) for part in version_str.split("."))
    return version_tuple >= MIN_SQLITE_VERSION, version_str


def _require_sqlite_version() -> None:
    """Fail fast and clearly rather than let a version-gated DDL crash cryptically.

    Without this, an old sqlite3 build fails deep inside `_initialize_schema`
    (or on first access to an already-created fts5 table) with a bare
    `OperationalError: unrecognized option`, which is what let the 2026-09-26
    factory incident masquerade as "catalogd unavailable" three layers away.
    """

    is_compatible, version_str = check_sqlite_version()
    if is_compatible:
        return
    required = ".".join(str(part) for part in MIN_SQLITE_VERSION)
    raise SearchdSqliteTooOld(
        f"searchd requires SQLite >= {required} (found {version_str}). "
        "Install the pinned pysqlite3 build from docker/runtime.dockerfile "
        "(stage pysqlite-builder) so zerg.bootstrap_sqlite can alias sqlite3 "
        "to it, or run searchd on a Python whose stdlib sqlite3 already links "
        f">= {required}."
    )


def open_search_database(path: Path) -> sqlite3.Connection:
    _require_sqlite_version()
    path.parent.mkdir(parents=True, exist_ok=True)
    if path.is_symlink():
        raise RuntimeError("searchd database path must not be a symlink")
    connection: sqlite3.Connection | None = None
    corrupt = False
    try:
        connection = _connect(path)
        incompatible = _existing_store_is_incompatible(connection)
    except sqlite3.DatabaseError:
        if connection is not None:
            connection.close()
        incompatible = True
        corrupt = True
    previous: Path | None = None
    if incompatible:
        if connection is not None:
            connection.close()
        previous = None if corrupt else _set_aside_previous_store(path)
        _discard_derived_store(path)
        connection = _connect(path)
    assert connection is not None
    _initialize_schema(connection)
    if previous is not None:
        try:
            _carry_over_embeddings(connection, previous)
        finally:
            _discard_derived_store(previous)
    return connection


def _set_aside_previous_store(path: Path) -> Path | None:
    """Keep a replaced store long enough to copy its embeddings out."""

    if not path.exists():
        return None
    previous = path.with_name(f"{path.name}.previous")
    _discard_derived_store(previous)
    try:
        path.rename(previous)
        wal = Path(f"{path}-wal")
        if wal.exists():
            wal.rename(Path(f"{previous}-wal"))
    except OSError:
        logger.warning("searchd could not set aside the previous store; embeddings will be recomputed", exc_info=True)
        _discard_derived_store(previous)
        return None
    return previous


def _carry_over_embeddings(connection: sqlite3.Connection, previous: Path) -> int:
    """Copy episode vectors from the store a schema change replaced.

    Vectors depend on the episode text and the model, not on this store's
    layout, and the embedding projector reuses a stored vector whenever its
    episode's content hash still matches. Without this, every generation bump
    recomputed the whole corpus: after hours of rebuild the T5 eval store had
    re-embedded 5,950 of 31,223 sessions. Publications are not copied, and the
    dense index serves a vector only once its generation and revision match
    the session's current publication, so a carried vector waits for the
    projector to confirm it. Anything unexpected here costs only a recompute.
    """

    try:
        connection.execute("ATTACH DATABASE ? AS previous", (str(previous),))
    except sqlite3.DatabaseError:
        logger.warning("searchd could not open the previous store; embeddings will be recomputed", exc_info=True)
        return 0
    copied = 0
    try:
        old_columns = {str(row[1]) for row in connection.execute("PRAGMA previous.table_info(episode_embeddings)").fetchall()}
        new_columns = connection.execute("PRAGMA main.table_info(episode_embeddings)").fetchall()
        required = {str(row[1]) for row in new_columns if row[3] and row[4] is None and not row[5]}
        if old_columns and required <= old_columns and "start_order_time_us" in old_columns:
            shared = ", ".join(str(row[1]) for row in new_columns if str(row[1]) in old_columns and str(row[1]) != "id")
            connection.execute("BEGIN IMMEDIATE")
            try:
                copied = connection.execute(
                    f"INSERT OR IGNORE INTO main.episode_embeddings ({shared}) "
                    f"SELECT {shared} FROM previous.episode_embeddings WHERE start_order_time_us IS NOT NULL"
                ).rowcount
                connection.execute("COMMIT")
            except sqlite3.DatabaseError:
                connection.execute("ROLLBACK")
                raise
    except sqlite3.DatabaseError:
        logger.warning("searchd could not carry embeddings over; they will be recomputed", exc_info=True)
        copied = 0
    finally:
        connection.execute("DETACH DATABASE previous")
    logger.info("searchd carried %d episode embeddings into the new store", copied)
    return copied


# A search runs several chunked FTS statements on one connection; with
# SQLite's 2 MB default each statement re-read the same FTS structure, docsize
# and sessions pages. Measured on a copy of david010's store (SQLite
# 3.51.3, real SearchStore.search, 25 results): 64 MB cut bytes read per search
# by 15-52% (226.7 -> 193.6 MB, 87.8 -> 42.1 MB, 129.3 -> 95.1 MB). searchd
# opens four read connections, so at most 256 MB, filled only as used.
READ_CACHE_KIB = 64 * 1024


def open_search_read_database(path: Path) -> sqlite3.Connection:
    """Open one read-only WAL connection after the writer has initialized schema."""

    _require_sqlite_version()
    if path.is_symlink():
        raise RuntimeError("searchd database path must not be a symlink")
    connection = sqlite3.connect(f"{path.as_uri()}?mode=ro", uri=True, timeout=5.0, isolation_level=None, check_same_thread=False)
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA query_only=ON")
    connection.execute("PRAGMA busy_timeout=5000")
    connection.execute(f"PRAGMA cache_size=-{READ_CACHE_KIB}")
    return connection


# SQLite never shrinks a WAL on its own: after one reindex burst the dogfood
# search.db-wal sat at 2.36 GB while holding 396 live frames (0.1%). With a
# limit, the file is truncated back to it each time a checkpoint rewinds the log.
WAL_SIZE_LIMIT_BYTES = 64 * 1024 * 1024
# startup_maintenance analyzes a new store while it is empty, recording
# events_fts_data as a 2-row table. With that statistic FTS5's segment-delete
# range query scans the whole table after every merge, so each commit of a
# rebuild read the index again (45 -> 230 MB per commit over 140 MB, quadratic)
# until the next optimize, a day later. Publish maintenance therefore
# re-analyzes the FTS data tables each time the database has doubled since
# their last analysis: a few times over a rebuild, never in steady state, and
# the same on every SQLite (PRAGMA optimize's all-tables flag needs 3.46, and
# CI's stdlib is 3.45). One ANALYZE of a 96k-row events_fts_data took 130 ms.
OPTIMIZE_INTERVAL_SECONDS = 86_400
# A passive checkpoint after every publication copied each pass's pages into
# the database file at once, so a page touched by consecutive passes (FTS
# segments, b-tree interiors, sessions) was written once per pass. At most
# one explicit checkpoint a minute lets those writes coalesce. The WAL stays
# bounded regardless: SQLite's automatic checkpoint still runs at 1,000 pages
# and journal_size_limit truncates the file after a checkpoint.
CHECKPOINT_INTERVAL_SECONDS = 60.0
FTS_STATISTICS_GROWTH_FACTOR = 2


def _connect(path: Path) -> sqlite3.Connection:
    connection = sqlite3.connect(path, timeout=5.0, isolation_level=None, check_same_thread=False)
    connection.row_factory = sqlite3.Row
    connection.execute("PRAGMA journal_mode=WAL")
    connection.execute("PRAGMA synchronous=NORMAL")
    connection.execute("PRAGMA busy_timeout=5000")
    connection.execute(f"PRAGMA journal_size_limit={WAL_SIZE_LIMIT_BYTES}")
    # Bounds any ANALYZE that PRAGMA optimize decides to run to a sample.
    connection.execute("PRAGMA analysis_limit=400")
    return connection


def _existing_store_is_incompatible(connection: sqlite3.Connection) -> bool:
    tables = {
        str(row[0])
        for row in connection.execute(
            "SELECT name FROM sqlite_master WHERE type IN ('table', 'view') AND name NOT LIKE 'sqlite_%'"
        ).fetchall()
    }
    if not tables:
        return False
    if "search_meta" not in tables:
        return True
    row = connection.execute("SELECT schema_version, schema_generation, store_id FROM search_meta WHERE singleton = 1").fetchone()
    if row is None or (row["schema_version"], row["schema_generation"]) != (SCHEMA_VERSION, SCHEMA_GENERATION):
        return True
    try:
        return str(UUID(str(row["store_id"]))) != row["store_id"]
    except ValueError:
        return True


def _discard_derived_store(path: Path) -> None:
    for candidate in (path, Path(f"{path}-wal"), Path(f"{path}-shm")):
        candidate.unlink(missing_ok=True)


def _initialize_schema(connection: sqlite3.Connection) -> None:
    connection.executescript(
        """
        CREATE TABLE IF NOT EXISTS search_meta (
            singleton INTEGER PRIMARY KEY CHECK (singleton = 1),
            schema_version INTEGER NOT NULL,
            schema_generation TEXT NOT NULL,
            store_id TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            fts_analyzed_pages INTEGER
        );
        -- One row per session: scope, visibility and counts live here and
        -- nowhere else, so a visibility change writes one row. `sid` is the
        -- integer every other table names a session by.
        CREATE TABLE IF NOT EXISTS sessions (
            sid INTEGER PRIMARY KEY,
            session_id TEXT NOT NULL UNIQUE,
            generation_id TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            desired_revision INTEGER NOT NULL,
            indexed_through INTEGER NOT NULL,
            object_count INTEGER NOT NULL,
            object_set_hash TEXT NOT NULL,
            event_count INTEGER NOT NULL,
            user_messages INTEGER NOT NULL,
            assistant_messages INTEGER NOT NULL,
            tool_calls INTEGER NOT NULL,
            is_sidechain INTEGER NOT NULL,
            hidden_from_default_timeline INTEGER,
            test_scope_visible INTEGER NOT NULL DEFAULT 0,
            user_hidden_from_timeline INTEGER NOT NULL DEFAULT 0,
            source_commit_seq INTEGER NOT NULL DEFAULT 0,
            tombstoned INTEGER NOT NULL DEFAULT 0,
            project TEXT,
            provider TEXT NOT NULL,
            environment TEXT NOT NULL,
            origin_kind TEXT,
            cwd TEXT,
            git_repo TEXT,
            started_at TEXT NOT NULL,
            published_at TEXT NOT NULL,
            device_id TEXT
        );
        CREATE INDEX IF NOT EXISTS ix_sessions_owner_revision
            ON sessions(owner_id, indexed_through, session_id);
        -- One row per render object: the per-source facts every event of it
        -- shares, its stored message counts, and its membership in the session's
        -- projection. The object is a member from added_revision until
        -- removed_revision (NULL while still a member); publication advances
        -- sessions.indexed_through, which is what makes a staged object visible
        -- to readers.
        CREATE TABLE IF NOT EXISTS objects (
            oid INTEGER PRIMARY KEY,
            object_id TEXT NOT NULL UNIQUE,
            sid INTEGER NOT NULL,
            generation_id TEXT NOT NULL,
            machine_id TEXT NOT NULL,
            opaque_source_id TEXT NOT NULL,
            source_epoch TEXT NOT NULL,
            event_count INTEGER NOT NULL,
            projection_hash TEXT NOT NULL,
            indexed_at TEXT NOT NULL,
            user_messages INTEGER,
            assistant_messages INTEGER,
            tool_calls INTEGER,
            is_sidechain INTEGER,
            added_revision INTEGER NOT NULL,
            removed_revision INTEGER
        );
        CREATE INDEX IF NOT EXISTS ix_objects_session ON objects(sid, object_id);
        -- `key` is order_time_us << 11 | tie. It is the primary key and the
        -- full-text rowid, so a time window is a rowid range and a walk by
        -- descending rowid is a walk from newest to oldest. Text is not stored
        -- here; the render object holds it.
        --
        -- Rows are narrow on purpose. The candidate walk used to fault one wide
        -- row per candidate (2.4 KB each, 36-93 MB for a broad query) to read
        -- twenty bytes of it. Everything per session or per source lives on
        -- sessions and objects, reached by integer key.
        CREATE TABLE IF NOT EXISTS events (
            key INTEGER PRIMARY KEY,
            sid INTEGER NOT NULL,
            oid INTEGER NOT NULL,
            record_ordinal INTEGER NOT NULL,
            source_position INTEGER NOT NULL,
            event_subordinal INTEGER NOT NULL,
            role TEXT NOT NULL,
            interaction_kind TEXT NOT NULL DEFAULT 'provider_system',
            title_eligible INTEGER NOT NULL DEFAULT 0,
            tool_name TEXT,
            branch_kind TEXT,
            event_id TEXT NOT NULL,
            UNIQUE(oid, record_ordinal)
        );
        CREATE INDEX IF NOT EXISTS ix_events_session ON events(sid, key);
        CREATE VIRTUAL TABLE IF NOT EXISTS events_fts USING fts5(
            content_text,
            tool_output_text,
            content='',
            contentless_delete=1,
            tokenize='unicode61 remove_diacritics 2'
        );
        CREATE TABLE IF NOT EXISTS episode_embeddings (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id TEXT NOT NULL,
            owner_id TEXT NOT NULL,
            generation_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            episode_ordinal INTEGER NOT NULL,
            event_index_start INTEGER,
            event_index_end INTEGER,
            -- Position of the episode's first event in the published generation.
            -- The index columns above are clean-message ordinals produced by the
            -- embedding sanitizer and cannot be resolved back to a transcript
            -- position here; without this an episode match can never carry
            -- evidence.
            start_order_time_us INTEGER,
            model TEXT NOT NULL,
            dims INTEGER NOT NULL,
            content_hash TEXT NOT NULL,
            embedding BLOB NOT NULL,
            updated_at TEXT NOT NULL,
            UNIQUE(session_id, episode_ordinal, model)
        );
        CREATE INDEX IF NOT EXISTS ix_episode_embeddings_session
            ON episode_embeddings(session_id);
        CREATE TABLE IF NOT EXISTS embedding_publications (
            session_id TEXT NOT NULL,
            model TEXT NOT NULL,
            dims INTEGER NOT NULL,
            generation_id TEXT NOT NULL,
            revision INTEGER NOT NULL,
            expected_episode_count INTEGER NOT NULL,
            completed_at TEXT NOT NULL,
            PRIMARY KEY(session_id, model)
        );
        CREATE INDEX IF NOT EXISTS ix_embedding_publications_space
            ON embedding_publications(model, dims, generation_id, revision);
        """
    )
    now = datetime.now(UTC).isoformat()
    existing = connection.execute("SELECT schema_version, schema_generation, store_id FROM search_meta WHERE singleton = 1").fetchone()
    if existing is None:
        connection.execute(
            """
            INSERT INTO search_meta(singleton, schema_version, schema_generation, store_id, updated_at)
            VALUES (1, ?, ?, ?, ?)
            """,
            (SCHEMA_VERSION, SCHEMA_GENERATION, str(uuid4()), now),
        )
    elif (existing["schema_version"], existing["schema_generation"]) != (SCHEMA_VERSION, SCHEMA_GENERATION):
        raise AssertionError("incompatible derived search store survived rebuild")


class SearchStore:
    def __init__(self, connection: sqlite3.Connection) -> None:
        self.connection = connection
        self._hydrator = RenderHydrator()
        self._worklog_snapshots: dict[str, _WorklogSnapshot] = {}
        self._last_optimize_mono = 0.0
        self._last_checkpoint_mono: float | None = None
        self._fts_analyzed_pages = self._recorded_fts_analyzed_pages()

    def _recorded_fts_analyzed_pages(self) -> int:
        """The database size at the FTS tables' last ANALYZE, kept across restarts.

        ANALYZE of a table with no index reads all of it; analysis_limit does
        not bound it. Starting from 0 in every process re-analyzed the FTS
        data table on the first publication after each start: 5.4 GB read and
        about 18 s on david010's 14 GB store (2026-12-10).
        """

        row = self.connection.execute("SELECT fts_analyzed_pages FROM search_meta WHERE singleton = 1").fetchone()
        if row is not None and row[0] is not None:
            return int(row[0])
        analyzed = (
            self.connection.execute("SELECT COUNT(*) FROM sqlite_schema WHERE name = 'sqlite_stat1'").fetchone()[0]
            and self.connection.execute("SELECT COUNT(*) FROM sqlite_stat1 WHERE tbl = 'events_fts_data'").fetchone()[0] == 1
        )
        return int(self.connection.execute("PRAGMA page_count").fetchone()[0]) if analyzed else 0

    def fts_structure(self, *, table: str) -> dict[str, object]:
        """Segment count, whether a merge is part done, and leaf pages in all and in the largest segment."""

        if table not in _FTS_TABLES:
            raise ValueError(f"unknown FTS table {table!r}")
        row = self.connection.execute(f"SELECT block FROM {table}_data WHERE id = 10").fetchone()
        segments, merging, leaf_pages, largest = _decode_fts_structure(bytes(row[0])) if row else (0, False, 0, 0)
        return {"segments": segments, "merging": merging, "leaf_pages": leaf_pages, "largest_leaf_pages": largest}

    def merge_fts_step(self, *, table: str, pages: int, start: bool) -> dict[str, object]:
        """Do one bounded slice of an FTS5 segment merge.

        `start` begins a merge of every segment into one (a negative page
        count); later slices continue it. Starting again while a merge is part
        done would throw its progress away, so callers check `fts_structure`
        first. Each call is one short transaction
        that writes about `pages` leaf pages, so it never holds the writer the
        way `optimize` does. FTS5 reports a finished merge by changing fewer
        than two rows.
        """

        if table not in _FTS_TABLES:
            raise ValueError(f"unknown FTS table {table!r}")
        before = self.connection.total_changes
        self.connection.execute(f"INSERT INTO {table}({table}, rank) VALUES('merge', ?)", (-pages if start else pages,))
        return {"done": self.connection.total_changes - before < 2}

    def startup_maintenance(self) -> None:
        """Run SQLite's bounded planner refresh outside interactive requests."""

        self.connection.execute("PRAGMA optimize=0x10002")
        self._last_optimize_mono = time.monotonic()

    def reset_e2e_user_data(self) -> dict[str, object]:
        """Clear the derived search corpus for one isolated browser-test run."""

        if os.getenv("ENVIRONMENT", "").strip() != "test:e2e" or os.getenv("TESTING", "").strip().lower() not in _TRUTHY_ENV:
            raise ValueError("E2E search reset is available only in test:e2e")
        tables = (
            "sessions",
            "events",
            "objects",
            "episode_embeddings",
            "embedding_publications",
        )
        cleared: dict[str, int] = {}
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            self.connection.execute("DELETE FROM events_fts")
            for table in tables:
                cursor = self.connection.execute(f"DELETE FROM {table}")
                cleared[table] = max(0, cursor.rowcount)
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        self._worklog_snapshots.clear()
        return {"reset": True, "rows_cleared": cleared}

    def prune_inactive_embedding_spaces(self, *, active_model: str) -> dict[str, int]:
        """Delete vectors that cannot be read by the single active space."""

        self.connection.execute("BEGIN IMMEDIATE")
        try:
            vectors = self.connection.execute(
                "DELETE FROM episode_embeddings WHERE model != ?",
                (active_model,),
            ).rowcount
            publications = self.connection.execute(
                "DELETE FROM embedding_publications WHERE model != ?",
                (active_model,),
            ).rowcount
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"vectors": max(0, vectors), "publications": max(0, publications)}

    def ping(self) -> dict[str, object]:
        row = self.connection.execute(f"SELECT COUNT(*) AS count FROM sessions WHERE {_PUBLISHED}").fetchone()
        metadata = self.connection.execute("SELECT store_id FROM search_meta WHERE singleton = 1").fetchone()
        return {
            "ready": True,
            "schema_version": SCHEMA_VERSION,
            "schema_generation": SCHEMA_GENERATION,
            "store_id": str(metadata["store_id"]),
            "published_sessions": int(row["count"]),
        }

    def search_coverage(self, *, owner_id: str) -> dict[str, object]:
        """Describe what the index actually holds for one owner.

        An empty search result is ambiguous on its own: it can mean the corpus
        does not contain the thing, or that the corpus does not contain that
        *kind* of thing. An agent told only "0 results" has to guess, and the
        cheap guess -- "this provider must not be indexed" -- produced a
        confident false claim about a session that had simply never been
        ingested. Returning the scope alongside the zero makes the difference
        legible without another round trip.
        """

        row = self.connection.execute(
            """
            SELECT COUNT(*) AS sessions, MIN(started_at) AS oldest, MAX(started_at) AS newest
            FROM sessions WHERE owner_id = ?
            """,
            (owner_id,),
        ).fetchone()
        providers = [
            str(entry["provider"])
            for entry in self.connection.execute(
                "SELECT DISTINCT provider FROM sessions WHERE owner_id = ? AND provider IS NOT NULL ORDER BY provider",
                (owner_id,),
            ).fetchall()
        ]
        return {
            "indexed_sessions": int(row["sessions"] or 0),
            "providers": providers,
            "oldest_session_at": str(row["oldest"]) if row["oldest"] else None,
            "newest_session_at": str(row["newest"]) if row["newest"] else None,
        }

    def index_object(
        self,
        *,
        session_id: str,
        generation_id: str,
        object_id: str,
        desired_revision: int,
        provider: str,
        machine_id: str,
        project: str | None,
        environment: str,
        cwd: str | None,
        git_repo: str | None,
        opaque_source_id: str,
        source_epoch: str,
        records: list[dict[str, Any]],
    ) -> dict[str, object]:
        """Index one render object in its own transaction (see index_objects)."""

        return self.index_objects(
            objects=[
                {
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "object_id": object_id,
                    "desired_revision": desired_revision,
                    "provider": provider,
                    "machine_id": machine_id,
                    "project": project,
                    "environment": environment,
                    "cwd": cwd,
                    "git_repo": git_repo,
                    "opaque_source_id": opaque_source_id,
                    "source_epoch": source_epoch,
                    "records": records,
                }
            ]
        )["results"][0]

    def index_objects(self, *, objects: list[dict[str, Any]]) -> dict[str, Any]:
        """Index render objects in one transaction.

        A revision's new objects used to commit one by one, and every FTS5
        transaction flushes its own level-0 segment, so a live session left a
        stream of tiny segments for automerge to rewrite, plus one WAL commit
        per object. One transaction per batch writes one segment. The
        identity checks that may read a render object run before the writer
        transaction opens, as before.
        """

        prepared = [self._prepare_index_object(**item) for item in objects]
        results: list[dict[str, object]] = []
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            for item, (now, projection_hash, stored_hash) in zip(objects, prepared, strict=True):
                results.append(self._index_object_rows(now=now, projection_hash=projection_hash, stored_hash=stored_hash, **item))
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"results": results}

    def _prepare_index_object(
        self,
        *,
        session_id: str,
        generation_id: str,
        object_id: str,
        desired_revision: int,
        provider: str,
        machine_id: str,
        project: str | None,
        environment: str,
        cwd: str | None,
        git_repo: str | None,
        opaque_source_id: str,
        source_epoch: str,
        records: list[dict[str, Any]],
    ) -> tuple[str, str, str | None]:
        now = datetime.now(UTC).isoformat()
        projection_hash = _object_projection_hash(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            provider=provider,
            machine_id=machine_id,
            opaque_source_id=opaque_source_id,
            source_epoch=source_epoch,
            records=records,
        )
        # Identity replays may need to inspect the render object, but never while
        # holding the writer transaction open.
        existing_before = self.connection.execute(_EXISTING_OBJECT_SQL, (object_id,)).fetchone()
        stored_hash = (
            self._stored_object_projection_hash(existing=existing_before, object_id=object_id)
            if existing_before is not None
            and (existing_before["projection_hash"] != projection_hash or int(existing_before["event_count"]) != len(records))
            else None
        )
        return now, projection_hash, stored_hash

    def _index_object_rows(
        self,
        *,
        now: str,
        projection_hash: str,
        stored_hash: str | None,
        session_id: str,
        generation_id: str,
        object_id: str,
        desired_revision: int,
        provider: str,
        machine_id: str,
        project: str | None,
        environment: str,
        cwd: str | None,
        git_repo: str | None,
        opaque_source_id: str,
        source_epoch: str,
        records: list[dict[str, Any]],
    ) -> dict[str, object]:
        existing = self.connection.execute(_EXISTING_OBJECT_SQL, (object_id,)).fetchone()
        if existing is not None:
            exact = existing["projection_hash"] == projection_hash and int(existing["event_count"]) == len(records)
            if not exact:
                same_empty_object = (
                    not records
                    and int(existing["event_count"]) == 0
                    and existing["session_id"] == session_id
                    and existing["generation_id"] == generation_id
                )
                if (not same_empty_object and stored_hash != projection_hash) or int(existing["event_count"]) != len(records):
                    raise ValueError("indexed object identity conflicts with existing derived rows")
            # Semantic classification is recoverable from a later raw
            # replay. It is deliberately excluded from the object
            # identity hash, so a control row can be reclassified without
            # duplicating the object or poisoning the derived index.
            oid = int(existing["oid"])
            self._update_existing_object_semantics(oid=oid, provider=provider, records=records)
            self.connection.execute(
                "UPDATE objects SET projection_hash = ?, indexed_at = ? WHERE oid = ?",
                (projection_hash, now, oid),
            )
            self._admit_member(oid=oid, revision=desired_revision)
            return {
                "created": False,
                "exact_replay": True,
                "identity_upgraded": not exact,
                "event_count": len(records),
            }
        # The session row exists from its first object, so events can name it by
        # integer. Until publication it carries no generation: every reader of
        # published sessions filters on `_PUBLISHED`, and no event joins to it.
        session = self.connection.execute("SELECT sid FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
        if session is None:
            sid = self.connection.execute(
                """
                INSERT INTO sessions(
                    session_id, generation_id, owner_id, desired_revision, indexed_through, object_count, object_set_hash,
                    event_count, user_messages, assistant_messages, tool_calls, is_sidechain,
                    provider, environment, started_at, published_at
                ) VALUES (?, '', '', 0, 0, 0, '', 0, 0, 0, 0, 0, ?, ?, '', '')
                """,
                (session_id, provider, environment),
            ).lastrowid
        else:
            sid = int(session["sid"])
        oid = self.connection.execute(
            """
            INSERT INTO objects(
                object_id, sid, generation_id, machine_id, opaque_source_id, source_epoch,
                event_count, projection_hash, indexed_at, added_revision
            ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
            """,
            (
                object_id,
                sid,
                generation_id,
                machine_id,
                opaque_source_id,
                source_epoch,
                len(records),
                projection_hash,
                now,
                desired_revision,
            ),
        ).lastrowid
        for record in records:
            # searchd receives parser-owned semantic facts from the
            # storage projector. It has no complete raw-provider window,
            # so sequence-dependent controls must be resolved upstream;
            # this fallback only preserves the normalized fact (or the
            # ordinary-message default) while indexing.
            interaction = classify_provider_interaction(
                provider,
                role=str(record.get("role") or ""),
                content_text=record.get("content_text"),
                interaction_kind=record.get("interaction_kind"),
                source_surface="provider_file",
            )
            key = self._allocate_fast_key(int(record["order_time_us"]))
            self.connection.execute(
                """
                INSERT INTO events(
                    key, sid, oid, record_ordinal, source_position, event_subordinal,
                    role, interaction_kind, title_eligible, tool_name, branch_kind, event_id
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                """,
                (
                    key,
                    sid,
                    oid,
                    record["record_ordinal"],
                    record["source_position"],
                    record["event_subordinal"],
                    record["role"],
                    interaction["interaction_kind"],
                    1 if interaction["title_eligible"] else 0,
                    record.get("tool_name"),
                    record.get("branch_kind"),
                    record["event_id"],
                ),
            )
            if _is_fts_indexable_event(
                role=str(record["role"]),
                interaction_kind=interaction["interaction_kind"],
                title_eligible=bool(interaction["title_eligible"]),
            ):
                self._insert_fts(key, record)
        counts = dict(self.connection.execute(_OBJECT_COUNTS_SQL, (oid,)).fetchone())
        self.connection.execute(
            "UPDATE objects SET user_messages = ?, assistant_messages = ?, tool_calls = ?, is_sidechain = ? WHERE oid = ?",
            (*(int(counts[column]) for column in _OBJECT_COUNT_COLUMNS), oid),
        )
        return {"created": True, "exact_replay": False, "event_count": len(records)}

    def write_episode_embeddings(
        self,
        *,
        session_id: str,
        generation_id: str,
        model: str,
        dims: int,
        episodes: list[dict[str, Any]],
        owner_id: str = "",
        revision: int = 0,
        complete: bool = False,
        desired_episode_ordinals: list[int] | None = None,
        reused_episodes: list[dict[str, Any]] | None = None,
    ) -> dict[str, object]:
        written = 0
        skipped = 0
        now = datetime.now(UTC).isoformat()
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            published = self.connection.execute(
                f"SELECT generation_id, desired_revision, owner_id FROM sessions WHERE session_id = ? AND {_PUBLISHED}",
                (session_id,),
            ).fetchone()
            if published is None:
                raise ValueError("embedding session is not published")
            if (
                str(published["generation_id"]) != generation_id
                or int(published["desired_revision"]) != revision
                or str(published["owner_id"]) != owner_id
            ):
                raise ValueError("embedding write does not match the published session identity")
            for episode in episodes:
                existing = self.connection.execute(
                    "SELECT content_hash, dims, revision, generation_id, owner_id, start_order_time_us"
                    " FROM episode_embeddings WHERE session_id = ? AND episode_ordinal = ? AND model = ?",
                    (session_id, episode["episode_ordinal"], model),
                ).fetchone()
                if existing is not None and int(existing["revision"]) > revision:
                    skipped += 1
                    continue
                if existing is not None and existing["content_hash"] == episode["content_hash"] and int(existing["dims"]) == dims:
                    # Unchanged text may reuse the vector bytes, but not the
                    # provenance. Skipping the whole row left the old
                    # generation, revision, owner and locator in place, so a
                    # republished session kept vectors pointing at a superseded
                    # generation -- they still ranked, then failed to hydrate,
                    # while the current generation's vectors were absent.
                    provenance_matches = (
                        str(existing["generation_id"]) == generation_id
                        and int(existing["revision"]) == revision
                        and str(existing["owner_id"]) == owner_id
                        and existing["start_order_time_us"] == episode.get("start_order_time_us")
                    )
                    if provenance_matches:
                        skipped += 1
                        continue
                    self.connection.execute(
                        "UPDATE episode_embeddings SET generation_id = ?, revision = ?, owner_id = ?,"
                        " event_index_start = ?, event_index_end = ?, start_order_time_us = ?, updated_at = ?"
                        " WHERE session_id = ? AND episode_ordinal = ? AND model = ?",
                        (
                            generation_id,
                            revision,
                            owner_id,
                            episode["event_index_start"],
                            episode["event_index_end"],
                            episode.get("start_order_time_us"),
                            now,
                            session_id,
                            episode["episode_ordinal"],
                            model,
                        ),
                    )
                    written += 1
                    continue
                self.connection.execute(
                    """
                    INSERT INTO episode_embeddings(
                        session_id, owner_id, generation_id, revision, episode_ordinal, event_index_start, event_index_end,
                        start_order_time_us, model, dims, content_hash, embedding, updated_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                    ON CONFLICT(session_id, episode_ordinal, model) DO UPDATE SET
                        owner_id=excluded.owner_id, generation_id=excluded.generation_id, revision=excluded.revision,
                        event_index_start=excluded.event_index_start,
                        event_index_end=excluded.event_index_end,
                        start_order_time_us=excluded.start_order_time_us,
                        dims=excluded.dims,
                        content_hash=excluded.content_hash,
                        embedding=excluded.embedding,
                        updated_at=excluded.updated_at
                    """,
                    (
                        session_id,
                        owner_id,
                        generation_id,
                        revision,
                        episode["episode_ordinal"],
                        episode["event_index_start"],
                        episode["event_index_end"],
                        episode.get("start_order_time_us"),
                        model,
                        dims,
                        episode["content_hash"],
                        episode["embedding"],
                        now,
                    ),
                )
                written += 1
            for episode in reused_episodes or []:
                existing = self.connection.execute(
                    "SELECT content_hash, dims, revision, generation_id, owner_id, start_order_time_us"
                    " FROM episode_embeddings WHERE session_id = ? AND episode_ordinal = ? AND model = ?",
                    (session_id, episode["episode_ordinal"], model),
                ).fetchone()
                if existing is None or str(existing["content_hash"]) != episode["content_hash"] or int(existing["dims"]) != dims:
                    raise ValueError("reused embedding does not match stored content")
                if int(existing["revision"]) > revision:
                    skipped += 1
                    continue
                provenance_matches = (
                    str(existing["generation_id"]) == generation_id
                    and int(existing["revision"]) == revision
                    and str(existing["owner_id"]) == owner_id
                    and existing["start_order_time_us"] == episode.get("start_order_time_us")
                )
                if provenance_matches:
                    skipped += 1
                    continue
                self.connection.execute(
                    "UPDATE episode_embeddings SET generation_id = ?, revision = ?, owner_id = ?,"
                    " event_index_start = ?, event_index_end = ?, start_order_time_us = ?, updated_at = ?"
                    " WHERE session_id = ? AND episode_ordinal = ? AND model = ?",
                    (
                        generation_id,
                        revision,
                        owner_id,
                        episode["event_index_start"],
                        episode["event_index_end"],
                        episode.get("start_order_time_us"),
                        now,
                        session_id,
                        episode["episode_ordinal"],
                        model,
                    ),
                )
                written += 1
            if complete:
                # `desired_episode_ordinals` is the caller's full current chunk set,
                # not just the ordinals rewritten in this call -- a completion pass
                # can span multiple write_episode_embeddings calls, and chunks whose
                # hash already matched are never sent as `episodes` at all. Without
                # this, a "complete" write for a partial batch (or an unchanged
                # session sending zero episodes) would delete every episode not in
                # that one call, including still-current ones.
                ordinals = (
                    desired_episode_ordinals
                    if desired_episode_ordinals is not None
                    else [episode["episode_ordinal"] for episode in episodes]
                )
                suffix = f" AND episode_ordinal NOT IN ({','.join('?' for _ in ordinals)})" if ordinals else ""
                self.connection.execute(
                    f"DELETE FROM episode_embeddings WHERE session_id = ? AND model = ?{suffix}", (session_id, model, *ordinals)
                )
                self.connection.execute(
                    """
                    INSERT INTO embedding_publications(
                        session_id, model, dims, generation_id, revision,
                        expected_episode_count, completed_at
                    ) VALUES (?, ?, ?, ?, ?, ?, ?)
                    ON CONFLICT(session_id, model) DO UPDATE SET
                        dims=excluded.dims,
                        generation_id=excluded.generation_id,
                        revision=excluded.revision,
                        expected_episode_count=excluded.expected_episode_count,
                        completed_at=excluded.completed_at
                    """,
                    (session_id, model, dims, generation_id, revision, len(ordinals), now),
                )
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"written": written, "skipped": skipped}

    def read_episode_embedding_hashes(self, *, session_id: str, model: str, dims: int | None = None) -> dict[str, object]:
        # The vector bytes are reusable across render generations and revisions
        # when the episode content hash is unchanged. The write path already
        # updates generation/revision provenance on such a reuse; restricting
        # this lookup to the current fence made every active session re-embed
        # its entire history on every shipped turn.
        sql = """
            SELECT e.episode_ordinal, e.content_hash
            FROM episode_embeddings e
            WHERE e.session_id = ? AND e.model = ?
        """
        params: tuple[object, ...] = (session_id, model)
        if dims is not None:
            sql += " AND e.dims = ?"
            params += (dims,)
        rows = self.connection.execute(sql, params).fetchall()
        published = self.connection.execute(
            f"SELECT generation_id, desired_revision FROM sessions WHERE session_id = ? AND {_PUBLISHED}",
            (session_id,),
        ).fetchone()
        # JSON object keys are strings; the projector converts them back to ordinals.
        return {
            "hashes": {str(row["episode_ordinal"]): str(row["content_hash"]) for row in rows},
            "published_generation_id": str(published["generation_id"]) if published is not None else None,
            "published_revision": str(published["desired_revision"]) if published is not None else None,
        }

    def read_embedding_source(
        self,
        *,
        session_id: str,
        expected_generation_id: str | None,
        expected_revision: int | None,
        after: tuple[int, str, str, str, str, int, int, int] | None,
        limit: int,
    ) -> dict[str, object]:
        """Read one fenced page of the semantic projection used for embedding."""

        published = self.connection.execute(
            f"SELECT generation_id, desired_revision, owner_id, provider, event_count FROM sessions WHERE session_id = ? AND {_PUBLISHED}",
            (session_id,),
        ).fetchone()
        if published is None:
            return {"found": False}
        generation_id = str(published["generation_id"])
        revision = int(published["desired_revision"])
        if expected_generation_id is not None and expected_generation_id != generation_id:
            raise ValueError("embedding source generation changed during pagination")
        if expected_revision is not None and expected_revision != revision:
            raise ValueError("embedding source revision changed during pagination")
        # Keys run in time order, so the cursor's time is a key range on the
        # session's index and rows arrive grouped by microsecond. The
        # projector's order inside one microsecond (machine, provider, source,
        # epoch, position, subordinal, ordinal) is applied here, one group at
        # a time, instead of sorting the whole session in SQL.
        first_key = _ROWID_FLOOR if after is None else after[0] << _FAST_KEY_TIE_BITS
        cursor = self.connection.execute(
            f"""
            SELECT {_ORDER_TIME_SQL} AS order_time_us, o.machine_id, s.provider,
                   o.opaque_source_id, o.source_epoch, e.source_position,
                   e.event_subordinal, e.record_ordinal, e.role,
                   o.object_id AS source_object_id, e.interaction_kind, e.tool_name
              FROM sessions s
              CROSS JOIN events e ON e.sid = s.sid
              CROSS JOIN objects o
                ON o.oid = e.oid AND o.generation_id = s.generation_id AND {_member_at("o", "s.indexed_through")}
             WHERE s.session_id = ? AND e.key >= ?
             ORDER BY e.key
            """,
            (session_id, first_key),
        )
        try:
            rows = _embedding_source_order(cursor, after=after, want=limit + 1)
        finally:
            cursor.close()
        total = int(published["event_count"])
        hydration = self._hydrator.hydrate([dict(row) for row in rows[:limit]], byte_budget=_EMBEDDING_SOURCE_PAGE_BYTES)
        hydrated_rows = hydration.rows
        records: list[dict[str, object]] = []
        payload_bytes = 0
        returned_rows = []
        for row in hydrated_rows:
            record: dict[str, object] = {
                "timestamp": int(row["order_time_us"]),
                "machine_id": str(row["machine_id"]),
                "provider": str(row["provider"]),
                "opaque_source_id": str(row["opaque_source_id"]),
                "source_epoch": str(row["source_epoch"]),
                "source_position": int(row["source_position"]),
                "event_subordinal": int(row["event_subordinal"]),
                "role": str(row["role"]),
                "content_text": row["content_text"],
                "interaction_kind": str(row["interaction_kind"]),
                "tool_name": row["tool_name"],
                "tool_output_text": row["tool_output_text"],
            }
            # The protocol limit applies after JSON escaping. Measuring raw
            # UTF-8 undercounts quotes, backslashes, newlines and controls,
            # which can otherwise turn a valid database page into an
            # unframeable response that retries forever.
            record_bytes = 512 + len(json.dumps(record, ensure_ascii=False, separators=(",", ":")).encode())
            if records and payload_bytes + record_bytes > _EMBEDDING_SOURCE_PAGE_BYTES:
                break
            records.append(record)
            returned_rows.append(row)
            payload_bytes += record_bytes
        if not records and total > 0 and after is None:
            raise ValueError("published embedding source event count is inconsistent")
        next_cursor = None
        if returned_rows:
            last = returned_rows[-1]
            next_cursor = [
                int(last["order_time_us"]),
                str(last["machine_id"]),
                str(last["provider"]),
                str(last["opaque_source_id"]),
                str(last["source_epoch"]),
                int(last["source_position"]),
                int(last["event_subordinal"]),
                int(last["record_ordinal"]),
            ]
        return {
            "found": True,
            "generation_id": generation_id,
            "revision": str(revision),
            "owner_id": str(published["owner_id"]),
            "provider": str(published["provider"]),
            "event_count": total,
            "records": records,
            "has_more": len(records) < len(rows) or not hydration.complete,
            "next_cursor": next_cursor,
        }

    def _update_existing_object_semantics(
        self,
        *,
        oid: int,
        provider: str,
        records: list[dict[str, Any]],
    ) -> None:
        """Apply a semantic correction and sync FTS rows while preserving immutable event rows.

        Only records whose classification changed are written.
        """

        stored = {
            int(row["record_ordinal"]): row
            for row in self.connection.execute(
                "SELECT key, record_ordinal, interaction_kind, title_eligible FROM events WHERE oid = ?", (oid,)
            ).fetchall()
        }
        for record in records:
            interaction = classify_provider_interaction(
                provider,
                role=str(record.get("role") or ""),
                content_text=record.get("content_text"),
                interaction_kind=record.get("interaction_kind"),
                source_surface="provider_file",
            )
            title_eligible_flag = 1 if interaction["title_eligible"] else 0
            row = stored.get(int(record["record_ordinal"]))
            if row is None or (row["interaction_kind"], int(row["title_eligible"])) == (
                interaction["interaction_kind"],
                title_eligible_flag,
            ):
                continue
            key = int(row["key"])
            self.connection.execute(
                "UPDATE events SET interaction_kind = ?, title_eligible = ? WHERE key = ?",
                (interaction["interaction_kind"], title_eligible_flag, key),
            )
            self.connection.execute(
                "UPDATE objects SET user_messages = NULL, assistant_messages = NULL, tool_calls = NULL, is_sidechain = NULL WHERE oid = ?",
                (oid,),
            )
            self.connection.execute("DELETE FROM events_fts WHERE rowid = ?", (key,))
            if _is_fts_indexable_event(
                role=str(record.get("role") or ""),
                interaction_kind=interaction["interaction_kind"],
                title_eligible=bool(interaction["title_eligible"]),
            ):
                self._insert_fts(key, record)

    def _insert_fts(self, key: int, record: dict[str, Any]) -> None:
        self.connection.execute(
            "INSERT INTO events_fts(rowid, content_text, tool_output_text) VALUES (?, ?, ?)",
            (
                key,
                record.get("content_text"),
                _fts_tool_text(record.get("tool_input_text"), record.get("tool_output_text")),
            ),
        )

    def _stored_object_projection_hash(self, *, existing: sqlite3.Row, object_id: str) -> str | None:
        """Recompute an indexed object's identity hash from its rows and its render object."""

        session_id = str(existing["session_id"])
        generation_id = str(existing["generation_id"])
        event_count = int(existing["event_count"])
        rows = self.connection.execute(
            f"""
            SELECT e.event_id, e.record_ordinal, {_ORDER_TIME_SQL} AS order_time_us, e.source_position,
                   e.event_subordinal, e.role, e.tool_name, e.branch_kind, e.interaction_kind,
                   ? AS source_object_id
            FROM events e
            WHERE e.oid = ?
            ORDER BY e.record_ordinal ASC
            """,
            (object_id, int(existing["oid"])),
        ).fetchall()
        if len(rows) != event_count:
            return None
        hydration = self._hydrator.hydrate([dict(row) for row in rows], byte_budget=64 * 1024 * 1024, include_identity=True)
        rows = hydration.rows
        if not hydration.complete:
            return None
        if not rows:
            return None
        records = [
            {
                "event_id": str(row["event_id"]),
                "record_ordinal": int(row["record_ordinal"]),
                "order_time_us": int(row["order_time_us"]),
                "source_position": int(row["source_position"]),
                "event_subordinal": int(row["event_subordinal"]),
                "role": str(row["role"]),
                "interaction_kind": row["interaction_kind"],
                "content_text": row["content_text"],
                "tool_name": row["tool_name"],
                "tool_output_text": row["tool_output_text"],
                "tool_call_id": row["tool_call_id"],
                "thread_id": row["thread_id"],
                "branch_kind": row["branch_kind"],
            }
            for row in rows
        ]
        return _object_projection_hash(
            session_id=session_id,
            generation_id=generation_id,
            object_id=object_id,
            provider=str(existing["provider"]),
            machine_id=str(existing["machine_id"]),
            opaque_source_id=str(existing["opaque_source_id"]),
            source_epoch=str(existing["source_epoch"]),
            records=records,
        )

    def reuse_indexed_objects(
        self,
        *,
        session_id: str,
        generation_id: str,
        desired_revision: int,
        object_ids: list[str],
        after_object_id: str | None = None,
        through_end: bool = True,
    ) -> dict[str, object]:
        """Carry already-indexed objects into a new revision and note which left it.

        Render objects are content-addressed: an object_id that this store already
        holds under the same session and generation is byte-identical to the one
        the projector is about to decode, so the projector skips reading it.

        The projector walks the revision's whole object set in ascending id
        order, one batch per call. ``after_object_id`` is the previous batch's
        last id (None for the first batch) and ``through_end`` marks the last
        batch, so each call owns the id range (after_object_id, last id] (or
        to the end). Within that range an existing member that is not in the
        batch has left the revision: its range is closed at this revision and
        publication deletes it. An object that is still a member costs a read
        and no write; only objects that join or leave write a row.
        """

        if any(not isinstance(object_id, str) for object_id in object_ids) or any(left >= right for left, right in pairwise(object_ids)):
            raise ValueError("reuse object ids must be strictly ascending")
        if after_object_id is not None and object_ids and object_ids[0] <= after_object_id:
            raise ValueError("reuse object ids must follow after_object_id")
        reused: dict[str, int] = {}
        missing: list[str] = []
        removed = 0
        revision = desired_revision
        bounds = ["o.sid = ?"]
        params: list[object] = []
        if after_object_id is not None:
            bounds.append("o.object_id > ?")
            params.append(after_object_id)
        if not through_end:
            if not object_ids:
                return {"reused": reused, "missing": missing, "removed": removed}
            bounds.append("o.object_id <= ?")
            params.append(object_ids[-1])
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            sid_row = self.connection.execute("SELECT sid FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
            if sid_row is None:
                self.connection.execute("COMMIT")
                return {"reused": reused, "missing": list(object_ids), "removed": removed}
            members = {
                str(row["object_id"]): row
                for row in self.connection.execute(
                    f"""
                    SELECT o.oid, o.object_id, o.generation_id, o.added_revision, o.removed_revision, o.event_count
                    FROM objects o
                    WHERE {" AND ".join(bounds)}
                    """,
                    (int(sid_row["sid"]), *params),
                ).fetchall()
            }
            for object_id in object_ids:
                member = members.pop(object_id, None)
                if member is None or member["generation_id"] != generation_id:
                    # Either never indexed, or indexed under a different
                    # session/generation. Both mean the projector must do the
                    # real work; identity conflicts stay `index_object`'s job.
                    missing.append(object_id)
                    continue
                added = int(member["added_revision"])
                closed = member["removed_revision"]
                if added > revision or (closed is not None and int(closed) <= revision):
                    self._admit_member(oid=int(member["oid"]), revision=revision)
                reused[object_id] = int(member["event_count"])
            # Whatever is left in range was not listed for this revision.
            for member in members.values():
                added = int(member["added_revision"])
                closed = member["removed_revision"]
                if added <= revision and (closed is None or int(closed) > revision):
                    self.connection.execute("UPDATE objects SET removed_revision = ? WHERE oid = ?", (revision, int(member["oid"])))
                    removed += 1
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"reused": reused, "missing": missing, "removed": removed}

    def _admit_member(self, *, oid: int, revision: int) -> None:
        """Make one object a member at ``revision``; writes nothing if it already is."""

        self.connection.execute(
            """
            UPDATE objects SET
                added_revision = MIN(added_revision, ?),
                removed_revision = CASE WHEN removed_revision <= ? THEN NULL ELSE removed_revision END
            WHERE oid = ? AND (added_revision > ? OR removed_revision <= ?)
            """,
            (revision, revision, oid, revision, revision),
        )

    def publish_generation(
        self,
        *,
        session_id: str,
        generation_id: str,
        owner_id: str,
        desired_revision: int,
        object_count: int,
        object_set_hash: str,
        event_count: int,
        project: str | None,
        provider: str,
        environment: str,
        cwd: str | None,
        git_repo: str | None,
        started_at: str,
        device_id: str | None = None,
        hidden_from_default_timeline: bool = False,
        test_scope_visible: bool = False,
        origin_kind: str | None = None,
        user_hidden_from_timeline: bool = False,
        source_commit_seq: int = 0,
        tombstoned: bool = False,
    ) -> dict[str, object]:
        now = datetime.now(UTC).isoformat()
        previous = self.connection.execute(
            f"SELECT device_id FROM sessions WHERE session_id = ? AND {_PUBLISHED}",
            (session_id,),
        ).fetchone()
        device_identity_changed = previous is not None and previous["device_id"] != device_id
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            sid_row = self.connection.execute("SELECT sid FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
            objects = (
                self.connection.execute(
                    f"""
                    SELECT o.oid, o.object_id, o.event_count, o.user_messages, o.assistant_messages, o.tool_calls, o.is_sidechain
                    FROM objects o
                    WHERE o.sid = ? AND o.generation_id = ? AND {_member_at("o", "?")}
                    ORDER BY o.object_id ASC
                    """,
                    (int(sid_row["sid"]), generation_id, desired_revision, desired_revision),
                ).fetchall()
                if sid_row is not None
                else []
            )
            indexed_event_count = sum(int(row["event_count"]) for row in objects)
            indexed_object_set_hash = _object_set_hash([str(row["object_id"]) for row in objects])
            if len(objects) != object_count or indexed_event_count != event_count or indexed_object_set_hash != object_set_hash:
                self.connection.execute("ROLLBACK")
                return {
                    "published": False,
                    "projection_lag": True,
                    "indexed_objects": len(objects),
                    "indexed_events": indexed_event_count,
                    "indexed_object_set_hash": indexed_object_set_hash,
                }
            sid = int(sid_row["sid"]) if sid_row is not None else 0
            aggregates = self._published_counts(objects, sid=sid, generation_id=generation_id, desired_revision=desired_revision)
            self.connection.execute(
                """
                INSERT INTO sessions(
                    session_id, generation_id, owner_id, desired_revision, indexed_through,
                    object_count, object_set_hash, event_count,
                    user_messages, assistant_messages, tool_calls, is_sidechain,
                    hidden_from_default_timeline, test_scope_visible, origin_kind,
                    user_hidden_from_timeline, source_commit_seq, tombstoned,
                    project, provider, environment, cwd, git_repo, started_at, published_at, device_id
                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                ON CONFLICT(session_id) DO UPDATE SET
                    generation_id=excluded.generation_id,
                    owner_id=excluded.owner_id,
                    desired_revision=excluded.desired_revision,
                    indexed_through=excluded.indexed_through,
                    object_count=excluded.object_count,
                    object_set_hash=excluded.object_set_hash,
                    event_count=excluded.event_count,
                    user_messages=excluded.user_messages,
                    assistant_messages=excluded.assistant_messages,
                    tool_calls=excluded.tool_calls,
                    is_sidechain=excluded.is_sidechain,
                    hidden_from_default_timeline=CASE
                        WHEN excluded.source_commit_seq >= sessions.source_commit_seq
                        THEN excluded.hidden_from_default_timeline
                        ELSE sessions.hidden_from_default_timeline END,
                    test_scope_visible=CASE
                        WHEN excluded.source_commit_seq >= sessions.source_commit_seq
                        THEN excluded.test_scope_visible
                        ELSE sessions.test_scope_visible END,
                    origin_kind=CASE
                        WHEN excluded.source_commit_seq >= sessions.source_commit_seq
                        THEN excluded.origin_kind
                        ELSE sessions.origin_kind END,
                    user_hidden_from_timeline=CASE
                        WHEN excluded.source_commit_seq >= sessions.source_commit_seq
                        THEN excluded.user_hidden_from_timeline
                        ELSE sessions.user_hidden_from_timeline END,
                    source_commit_seq=MAX(sessions.source_commit_seq, excluded.source_commit_seq),
                    tombstoned=CASE
                        WHEN excluded.source_commit_seq >= sessions.source_commit_seq
                        THEN excluded.tombstoned
                        ELSE sessions.tombstoned END,
                    project=excluded.project,
                    provider=excluded.provider,
                    environment=excluded.environment,
                    cwd=excluded.cwd,
                    git_repo=excluded.git_repo,
                    started_at=excluded.started_at,
                    published_at=excluded.published_at,
                    device_id=excluded.device_id
                """,
                (
                    session_id,
                    generation_id,
                    owner_id,
                    desired_revision,
                    desired_revision,
                    object_count,
                    object_set_hash,
                    event_count,
                    int(aggregates["user_messages"] or 0),
                    int(aggregates["assistant_messages"] or 0),
                    int(aggregates["tool_calls"] or 0),
                    int(aggregates["is_sidechain"] or 0),
                    1 if hidden_from_default_timeline else 0,
                    1 if test_scope_visible else 0,
                    origin_kind,
                    1 if user_hidden_from_timeline else 0,
                    source_commit_seq,
                    1 if tombstoned else 0,
                    project,
                    provider,
                    environment,
                    cwd,
                    git_repo,
                    started_at,
                    now,
                    device_id,
                ),
            )
            if sid_row is not None:
                self._drop_departed_objects(sid=sid, generation_id=generation_id, revision=desired_revision)
            self.connection.execute(
                """
                DELETE FROM embedding_publications
                WHERE session_id = ? AND (generation_id != ? OR revision != ?)
                """,
                (session_id, generation_id, desired_revision),
            )
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        maintenance = self._maintain_after_publish()
        return {
            "published": True,
            "projection_lag": False,
            "indexed_through": str(desired_revision),
            "device_identity_changed": device_identity_changed,
            "maintenance": maintenance,
        }

    def _published_counts(self, objects: list[sqlite3.Row], *, sid: int, generation_id: str, desired_revision: int) -> dict[str, int]:
        """Sum the members' stored counts; count any member without them in one session pass first."""

        counts = {str(row["object_id"]): {column: row[column] for column in _OBJECT_COUNT_COLUMNS} for row in objects}
        if any(value is None for entry in counts.values() for value in entry.values()):
            for row in self.connection.execute(
                _SESSION_OBJECT_COUNTS_SQL, (sid, generation_id, desired_revision, desired_revision)
            ).fetchall():
                object_id = str(row["object_id"])
                if object_id not in counts:
                    continue
                fresh = {column: int(row[column]) for column in _OBJECT_COUNT_COLUMNS}
                counts[object_id] = fresh
                self.connection.execute(
                    "UPDATE objects SET user_messages = ?, assistant_messages = ?, tool_calls = ?, is_sidechain = ? WHERE object_id = ?",
                    (*fresh.values(), object_id),
                )
            for entry in counts.values():
                # A member with no events left no row in the pass above.
                for column in _OBJECT_COUNT_COLUMNS:
                    if entry[column] is None:
                        entry[column] = 0
        return {
            "user_messages": sum(int(entry["user_messages"]) for entry in counts.values()),
            "assistant_messages": sum(int(entry["assistant_messages"]) for entry in counts.values()),
            "tool_calls": sum(int(entry["tool_calls"]) for entry in counts.values()),
            "is_sidechain": max((int(entry["is_sidechain"]) for entry in counts.values()), default=0),
        }

    def _drop_departed_objects(self, *, sid: int, generation_id: str, revision: int) -> int:
        """Delete objects whose membership ended at or before this publication.

        That is every object a pass closed at or before ``revision`` and every
        object of an older generation. Their events and full-text rows go in
        the same transaction. Nothing is read when no object left, which is the
        ordinary append.
        """

        departed = "o.sid = ? AND (o.removed_revision <= ? OR (o.generation_id != ? AND o.added_revision <= ?))"
        params = (sid, revision, generation_id, revision)
        count = int(self.connection.execute(f"SELECT COUNT(*) FROM objects o WHERE {departed}", params).fetchone()[0])
        if not count:
            return 0
        self._delete_events(f"oid IN (SELECT o.oid FROM objects o WHERE {departed})", params)
        self.connection.execute(f"DELETE FROM objects WHERE oid IN (SELECT o.oid FROM objects o WHERE {departed})", params)
        return count

    def _allocate_fast_key(self, order_time_us: int) -> int:
        """The key of a new event: its time in the high bits, a tie-break in the low 11.

        An event keeps this key for life, as its primary key and its full-text
        rowid, so rowid order is time order whenever the event was indexed.
        """

        if order_time_us >= _FAST_KEY_MAX_ORDER_TIME_US:
            raise ValueError("event order_time_us must be less than 2**52 (valid through approximately 2112)")
        candidate_time = order_time_us
        while True:
            if candidate_time >= _FAST_KEY_MAX_ORDER_TIME_US:
                raise ValueError("event order_time_us ran out of rowid key space before 2**52")
            base = candidate_time << _FAST_KEY_TIE_BITS
            used = {
                int(row[0]) - base
                for row in self.connection.execute("SELECT key FROM events WHERE key >= ? AND key < ?", (base, base + _FAST_KEY_TIE_LIMIT))
            }
            for tie in range(_FAST_KEY_TIE_LIMIT):
                if tie not in used:
                    return base | tie
            # More than 2,048 events at a microsecond share the next microsecond's
            # key space; this preserves uniqueness and recency ordering.
            candidate_time += 1

    def search(
        self,
        *,
        owner_id: str,
        device_id: str | None = None,
        query: str,
        project: str | None,
        provider: str | None,
        environment: str | None,
        window_start_us: int | None,
        window_end_us: int | None,
        limit: int,
        include_snippets: bool = True,
        include_origin_hidden: bool = False,
        include_test: bool = False,
        deadline_ns: int | None = None,
    ) -> dict[str, object]:
        started_ns = time.monotonic_ns()
        fts_query, query_token_count, compiled_token_count = self._compile_fts_query(query)
        if not fts_query:
            return {"results": [], "query_token_count": query_token_count, "compiled_token_count": compiled_token_count}
        include_hidden_flag = 1 if include_origin_hidden else 0
        include_test_flag = 1 if include_test else 0
        filter_params = (
            fts_query,
            owner_id,
            device_id,
            device_id,
            include_hidden_flag,
            include_test_flag,
            project,
            project,
            provider,
            provider,
            environment,
            environment,
        )
        # The window is a rowid range on the walk: keys are time-ordered.
        first_key = _ROWID_FLOOR if window_start_us is None else window_start_us << _FAST_KEY_TIE_BITS
        end_key = _ROWID_CEILING if window_end_us is None else window_end_us << _FAST_KEY_TIE_BITS
        candidate_ceiling = max(limit, _CANDIDATE_CEILING)
        sql = _SEARCH_SQL
        walk_stop_ns = None if deadline_ns is None else started_ns + int(max(0, deadline_ns - started_ns) * _WALK_SHARE_OF_DEADLINE)

        # The walk is exact only when it ran out of matches. It is
        # `recent_bounded` when it stopped first, at the candidate ceiling or
        # at its share of the deadline.
        best: dict[str, sqlite3.Row] = {}
        cursor = end_key
        examined = 0
        exhausted = False
        walk_stop: str | None = None
        chunk_size = min(_WALK_FIRST_CHUNK, _WALK_CHUNK)
        ns_per_candidate = 0.0
        while True:
            take = min(chunk_size, candidate_ceiling - examined)
            if take <= 0:
                walk_stop = "candidate_ceiling"
                break
            if examined and walk_stop_ns is not None and time.monotonic_ns() + ns_per_candidate * take >= walk_stop_ns:
                walk_stop = "deadline"
                break
            chunk_started_ns = time.monotonic_ns()
            chunk = self.connection.execute(sql, (*filter_params, first_key, cursor, take, limit)).fetchall()
            ns_per_candidate = (time.monotonic_ns() - chunk_started_ns) / take
            chunk_size = min(chunk_size * 2, _WALK_CHUNK)
            if not chunk:
                exhausted = True
                break
            examined += int(chunk[0]["candidate_count"])
            for row in chunk:
                held = best.get(row["session_id"])
                if held is None or _walk_order(row) < _walk_order(held):
                    best[row["session_id"]] = row
            if len(best) > limit:
                best = dict(sorted(best.items(), key=lambda item: _walk_order(item[1]))[:limit])
            if int(chunk[0]["candidate_count"]) < take:
                exhausted = True
                break
            cursor = int(chunk[0]["walk_floor"])
        ranking_scope = "exact" if exhausted else "recent_bounded"
        rows = sorted(best.values(), key=_walk_order)
        result_rows = [dict(row) for row in rows]
        if include_snippets:
            # The page budget is for returned excerpts, not backing render
            # objects. A large turn must not make its ranked hit disappear.
            hydration = self._hydrator.hydrate(result_rows, byte_budget=1 << 60)
            hydrated = {int(row["search_event_id"]): row for row in hydration.rows}
            excerpt_bytes = 0
            excerpts_complete = True
            for row in result_rows:
                hydrated_row = hydrated.get(int(row["search_event_id"]))
                if hydrated_row is None:
                    row["content_snippet"] = None
                    row["tool_output_snippet"] = None
                    continue
                content_snippet = _query_excerpt(hydrated_row.get("content_text"), query)
                output_snippet = _query_excerpt(hydrated_row.get("tool_output_text"), query) or _query_excerpt(
                    hydrated_row.get("tool_input_text"), query
                )
                snippet_bytes = sum(len(value.encode()) for value in (content_snippet, output_snippet) if isinstance(value, str))
                if excerpt_bytes + snippet_bytes > 4 * 1024 * 1024:
                    content_snippet = output_snippet = None
                    excerpts_complete = False
                else:
                    excerpt_bytes += snippet_bytes
                row["content_snippet"] = content_snippet
                row["tool_output_snippet"] = output_snippet
        return {
            "results": [{k: v for k, v in row.items() if k not in ("candidate_count", "walk_floor")} for row in result_rows],
            "query_token_count": query_token_count,
            "compiled_token_count": compiled_token_count,
            "search_scope": "published",
            "ranking_scope": ranking_scope,
            "candidates_examined": examined,
            "walk_stop": walk_stop,
            "hydration_complete": hydration.complete and excerpts_complete if include_snippets else True,
        }

    def recall_context(
        self,
        *,
        owner_id: str,
        session_id: str,
        generation_id: str,
        search_event_id: int | None = None,
        start_order_time_us: int | None = None,
        before_turns: int,
        after_turns: int,
        max_content_bytes: int,
    ) -> dict[str, object]:
        """Return bounded clean neighbor evidence from the hit's published generation.

        A hit is located either by its searchd event id, the event's key
        (lexical), or by its position in the published ordering (semantic episodes, which know where
        they start but not which row that is).
        """

        if search_event_id is not None:
            target = self.connection.execute(
                _CONTEXT_TARGET_SQL,
                (search_event_id, session_id, generation_id, owner_id),
            ).fetchone()
        elif start_order_time_us is not None:
            target = self.connection.execute(
                _CONTEXT_TARGET_BY_POSITION_SQL,
                (session_id, generation_id, owner_id, start_order_time_us << _FAST_KEY_TIE_BITS),
            ).fetchone()
        else:
            return {
                "evidence_status": "unavailable",
                "evidence_reason": "hit_missing_locator",
                "context": [],
                "total_events": 0,
            }
        if target is None:
            return {
                "evidence_status": "unavailable",
                "evidence_reason": "hit_not_published",
                "context": [],
                "total_events": 0,
            }
        total_events = int(target["event_count"])
        position = int(target["search_event_id"])
        before = self.connection.execute(_CONTEXT_BEFORE_SQL, (session_id, generation_id, owner_id, position, before_turns + 1)).fetchall()
        after = self.connection.execute(_CONTEXT_AFTER_SQL, (session_id, generation_id, owner_id, position, after_turns)).fetchall()
        hydration = self._hydrator.hydrate(
            [dict(row) for row in reversed(before)] + [dict(row) for row in after],
            byte_budget=max_content_bytes * (before_turns + after_turns + 1),
            per_row_byte_cap=max_content_bytes,
        )
        context_rows = hydration.rows
        context, truncated, anchor_seen = _bounded_recall_context(
            context_rows,
            max_content_bytes=max_content_bytes,
            anchor_event_id=int(target["search_event_id"]),
        )
        if not anchor_seen:
            return {
                "evidence_status": "unavailable",
                "evidence_reason": "anchor_not_expandable",
                "context": [],
                "total_events": total_events,
            }
        return {
            "evidence_status": "partial" if truncated or not hydration.complete else "complete",
            "evidence_reason": "evidence_byte_budget_applied" if truncated or not hydration.complete else None,
            "anchor_event_id": int(target["search_event_id"]),
            "context": context,
            "total_events": total_events,
        }

    def _compile_fts_query(self, raw: str) -> tuple[str, int, int]:
        """Normalize only syntax; every user-supplied search term remains required."""

        fts_query = _fts_query(raw)
        tokens = [token.casefold() for token in re.findall(r"\w+", raw, flags=re.UNICODE)]
        return fts_query, len(tokens), len(tokens)

    def _maintain_after_publish(self) -> dict[str, int]:
        checkpoint: tuple[int, int, int] | None = None
        now_mono = time.monotonic()
        if self._last_checkpoint_mono is None or now_mono - self._last_checkpoint_mono >= CHECKPOINT_INTERVAL_SECONDS:
            checkpoint = tuple(self.connection.execute("PRAGMA wal_checkpoint(PASSIVE)").fetchone())
            self._last_checkpoint_mono = now_mono
        if time.monotonic() - self._last_optimize_mono >= OPTIMIZE_INTERVAL_SECONDS:
            self.connection.execute("PRAGMA optimize=0x10002")
            self._last_optimize_mono = time.monotonic()
        pages = int(self.connection.execute("PRAGMA page_count").fetchone()[0])
        if pages >= FTS_STATISTICS_GROWTH_FACTOR * self._fts_analyzed_pages:
            self.connection.execute("ANALYZE events_fts_data")
            # The first ANALYZE creates sqlite_stat1, so record the size after it.
            pages = int(self.connection.execute("PRAGMA page_count").fetchone()[0])
            self.connection.execute("UPDATE search_meta SET fts_analyzed_pages = ? WHERE singleton = 1", (pages,))
            self._fts_analyzed_pages = pages
        if checkpoint is None:
            return {"checkpoint_ran": 0}
        return {
            "checkpoint_ran": 1,
            "checkpoint_busy": int(checkpoint[0]),
            "checkpoint_log_pages": int(checkpoint[1]),
            "checkpointed_pages": int(checkpoint[2]),
        }

    def worklog_day(
        self,
        *,
        owner_id: str,
        window_start_us: int,
        window_end_us: int,
        include_test: bool,
        section: str,
        snapshot_id: str | None,
        offset: int,
        limit: int,
    ) -> dict[str, object]:
        self._expire_worklog_snapshots()
        if snapshot_id is None:
            if offset != 0:
                raise WorklogSnapshotError("invalid_snapshot", "a new worklog snapshot must start at offset zero")
            if len(self._worklog_snapshots) >= _WORKLOG_SNAPSHOT_LIMIT:
                raise WorklogSnapshotError("snapshot_capacity", "too many worklog snapshots are active")
            snapshot_id = str(uuid4())
            self.connection.execute("BEGIN")
            try:
                snapshot = self._build_worklog_snapshot(
                    owner_id=owner_id,
                    window_start_us=window_start_us,
                    window_end_us=window_end_us,
                    include_test=include_test,
                )
                self.connection.execute("COMMIT")
            except BaseException:
                self.connection.execute("ROLLBACK")
                raise
            self._worklog_snapshots[snapshot_id] = snapshot
        else:
            snapshot = self._worklog_snapshots.get(snapshot_id)
            if snapshot is None:
                raise WorklogSnapshotError("stale_snapshot", "worklog snapshot is missing or expired")
            if (
                snapshot.owner_id != owner_id
                or snapshot.window_start_us != window_start_us
                or snapshot.window_end_us != window_end_us
                or snapshot.include_test != include_test
            ):
                raise WorklogSnapshotError("snapshot_mismatch", "worklog snapshot does not match the request")
        items = snapshot.sessions if section == "sessions" else snapshot.events
        page = _bounded_snapshot_page(items, offset=offset, limit=limit)
        return {**page, "snapshot_id": snapshot_id}

    def release_worklog_snapshot(self, *, snapshot_id: str, owner_id: str) -> dict[str, object]:
        snapshot = self._worklog_snapshots.get(snapshot_id)
        if snapshot is None:
            return {"released": False}
        if snapshot.owner_id != owner_id:
            raise WorklogSnapshotError("snapshot_mismatch", "worklog snapshot does not belong to this owner")
        del self._worklog_snapshots[snapshot_id]
        return {"released": True}

    def _expire_worklog_snapshots(self) -> None:
        now = time.monotonic()
        for snapshot_id in [key for key, snapshot in self._worklog_snapshots.items() if snapshot.expires_mono <= now]:
            del self._worklog_snapshots[snapshot_id]

    def _build_worklog_snapshot(
        self,
        *,
        owner_id: str,
        window_start_us: int,
        window_end_us: int,
        include_test: bool,
    ) -> _WorklogSnapshot:
        sessions = self._collect_worklog_section(
            self._worklog_sessions,
            owner_id=owner_id,
            window_start_us=window_start_us,
            window_end_us=window_end_us,
            include_test=include_test,
        )
        events = self._collect_worklog_section(
            self._worklog_events,
            owner_id=owner_id,
            window_start_us=window_start_us,
            window_end_us=window_end_us,
            include_test=include_test,
        )
        # Pages are read in time order; the export lists each session's events together.
        events.sort(key=lambda item: (item["session_id"], item["search_event_id"]))
        total_bytes = sum(len(canonical_json(item).encode("utf-8")) for item in (*sessions, *events))
        if total_bytes > _WORKLOG_SNAPSHOT_BYTES:
            raise WorklogSnapshotError("export_too_large", "worklog snapshot exceeds the compatibility export budget")
        return _WorklogSnapshot(
            owner_id=owner_id,
            window_start_us=window_start_us,
            window_end_us=window_end_us,
            include_test=include_test,
            sessions=sessions,
            events=events,
            expires_mono=time.monotonic() + _WORKLOG_SNAPSHOT_TTL_SECONDS,
        )

    def _collect_worklog_section(self, query, **params) -> list[dict[str, Any]]:
        cursor: dict[str, Any] | None = None
        items: list[dict[str, Any]] = []
        for _page in range(_WORKLOG_SNAPSHOT_MAX_PAGES):
            page = query(cursor=cursor, limit=500, **params)
            page_items = page["items"]
            assert isinstance(page_items, list)
            items.extend(page_items)
            if page["has_more"] is not True:
                return items
            next_cursor = page["next_cursor"]
            if not isinstance(next_cursor, dict):
                raise WorklogSnapshotError("invalid_snapshot", "worklog snapshot cursor did not advance")
            cursor = next_cursor
        raise WorklogSnapshotError("export_too_large", "worklog snapshot contains too many records")

    def _worklog_sessions(
        self,
        *,
        owner_id: str,
        window_start_us: int,
        window_end_us: int,
        include_test: bool,
        cursor: dict[str, Any] | None,
        limit: int,
    ) -> dict[str, object]:
        first_order_us = cursor["first_order_us"] if cursor is not None else None
        cursor_started_at = cursor["started_at"] if cursor is not None else None
        cursor_session_id = cursor["session_id"] if cursor is not None else None
        # The window is a key range on events, so the day's work is read from
        # the primary key and joined up to its sessions; no session is visited
        # unless it has an event inside the window.
        # `+e.sid` keeps SQLite from satisfying the GROUP BY by scanning the
        # whole (sid, key) index in place of the key range.
        rows = self.connection.execute(
            f"""
            WITH active AS (
                SELECT e.sid,
                       MIN({_ORDER_TIME_SQL}) AS first_event_us,
                       MAX({_ORDER_TIME_SQL}) AS last_event_us,
                        MIN(CASE
                             WHEN {_CLEAN_RECALL_TURN_PREDICATE}
                           THEN {_ORDER_TIME_SQL}
                       END) AS first_message_us,
                        SUM(CASE
                             WHEN {_CLEAN_RECALL_TURN_PREDICATE}
                           THEN 1 ELSE 0
                       END) AS message_count,
                       COUNT(*) AS day_event_count
                FROM events e
                CROSS JOIN sessions s ON s.sid = e.sid
                CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
                WHERE e.key >= ? AND e.key < ?
                  AND s.owner_id = ?
                  AND (? = 1 OR s.environment NOT IN ('test', 'e2e'))
                  AND (COALESCE(s.hidden_from_default_timeline, 0) = 0
                       OR (? = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
                  AND COALESCE(s.user_hidden_from_timeline, 0) = 0
                  AND COALESCE(s.tombstoned, 0) = 0
                GROUP BY +e.sid
            )
            SELECT s.session_id, s.project, s.provider, s.cwd, s.git_repo, s.started_at,
                   s.user_messages, s.assistant_messages, s.tool_calls, s.is_sidechain,
                   s.indexed_through, active.first_event_us, active.last_event_us,
                   active.first_message_us, active.message_count, active.day_event_count,
                   COALESCE(active.first_message_us, active.first_event_us) AS first_order_us
            FROM active
            JOIN sessions s ON s.sid = active.sid
            WHERE (? IS NULL OR
                   (COALESCE(active.first_message_us, active.first_event_us), s.started_at, s.session_id)
                   > (?, ?, ?))
            ORDER BY first_order_us ASC, s.started_at ASC, s.session_id ASC
            LIMIT ?
            """,
            (
                window_start_us << _FAST_KEY_TIE_BITS,
                window_end_us << _FAST_KEY_TIE_BITS,
                owner_id,
                1 if include_test else 0,
                1 if include_test else 0,
                first_order_us,
                first_order_us,
                cursor_started_at,
                cursor_session_id,
                limit + 1,
            ),
        ).fetchall()
        return _bounded_worklog_page(rows, limit=limit, cursor_builder=_session_cursor)

    def _worklog_events(
        self,
        *,
        owner_id: str,
        window_start_us: int,
        window_end_us: int,
        include_test: bool,
        cursor: dict[str, Any] | None,
        limit: int,
    ) -> dict[str, object]:
        # Pages walk the window's keys in order; the cursor is the last key seen.
        first_key = window_start_us << _FAST_KEY_TIE_BITS
        if cursor is not None:
            first_key = max(first_key, int(cursor["search_event_id"]) + 1)
        rows = self.connection.execute(
            f"""
            SELECT s.session_id, e.role, o.object_id AS source_object_id, e.record_ordinal,
                   {_ORDER_TIME_SQL} AS order_time_us, e.key AS search_event_id
            FROM events e
            CROSS JOIN sessions s ON s.sid = e.sid
            CROSS JOIN objects o ON {_EVENT_IS_PUBLISHED}
            WHERE e.key >= ? AND e.key < ?
              AND s.owner_id = ?
              AND {_CLEAN_RECALL_TURN_PREDICATE}
              AND (? = 1 OR s.environment NOT IN ('test', 'e2e'))
              AND (COALESCE(s.hidden_from_default_timeline, 0) = 0
                   OR (? = 1 AND COALESCE(s.test_scope_visible, 0) = 1))
              AND COALESCE(s.user_hidden_from_timeline, 0) = 0
              AND COALESCE(s.tombstoned, 0) = 0
            ORDER BY e.key ASC
            LIMIT ?
            """,
            (
                first_key,
                window_end_us << _FAST_KEY_TIE_BITS,
                owner_id,
                1 if include_test else 0,
                1 if include_test else 0,
                limit + 1,
            ),
        ).fetchall()
        # The final row is only a SQL probe. Never consume it into the cursor:
        # it must become the first candidate on the next page.
        considered_rows = [dict(row) for row in rows[:limit]]
        normalized_rows = []
        hydration = self._hydrator.hydrate(considered_rows, byte_budget=_WORKLOG_PAGE_BYTES * 2)
        for item in hydration.rows:
            if not isinstance(item.get("content_text"), str):
                continue
            item["content_text"] = _bounded_worklog_content(item["content_text"])
            normalized_rows.append(item)
        page = _bounded_worklog_page(normalized_rows, limit=limit, cursor_builder=_event_cursor)
        sql_has_more = len(rows) > limit
        hydration_has_more = len(hydration.rows) < len(considered_rows)
        page["has_more"] = bool(page["has_more"] or sql_has_more or hydration_has_more or not hydration.complete)
        if page["has_more"]:
            # Skipped/null rows still consume a SQL position. If all considered
            # rows were skipped, advancing through the last hydrated row keeps
            # the snapshot finite without dropping the next SQL page.
            if page["items"]:
                page["next_cursor"] = _event_cursor(page["items"][-1])
            elif hydration.rows:
                page["next_cursor"] = _event_cursor(hydration.rows[-1])
            else:
                page["next_cursor"] = None
        return page

    def delete_session(self, *, session_id: str) -> dict[str, object]:
        changed = False
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            row = self.connection.execute("SELECT sid FROM sessions WHERE session_id = ?", (session_id,)).fetchone()
            if row is not None:
                sid = int(row["sid"])
                changed = self._delete_events("sid = ?", (sid,)) > 0
                changed = self.connection.execute("DELETE FROM objects WHERE sid = ?", (sid,)).rowcount > 0 or changed
                changed = self.connection.execute("DELETE FROM sessions WHERE sid = ?", (sid,)).rowcount > 0 or changed
            for table in ("episode_embeddings", "embedding_publications"):
                cursor = self.connection.execute(f"DELETE FROM {table} WHERE session_id = ?", (session_id,))
                changed = changed or cursor.rowcount > 0
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"deleted": True, "changed": changed}

    def _delete_events(self, predicate: str, params: tuple[object, ...]) -> int:
        """Keep contentless FTS postings in lockstep with event deletion.

        The predicate selects by `sid` or `oid`, so both statements walk an index.
        """

        count = int(self.connection.execute(f"SELECT COUNT(*) FROM events WHERE {predicate}", params).fetchone()[0])
        if count:
            self.connection.execute(f"DELETE FROM events_fts WHERE rowid IN (SELECT key FROM events WHERE {predicate})", params)
            self.connection.execute(f"DELETE FROM events WHERE {predicate}", params)
        return count

    def reclassify_session_origin(
        self,
        *,
        session_id: str,
        origin_kind: str,
        observed_at: str | None = None,
        source_commit_seq: int = 0,
    ) -> dict[str, object]:
        """Reclassify a session's hidden origin in the derived worklog/search index.

        Mirrors the catalogd-side reclassify so the worklog line and default
        search drop the session without waiting for a re-publish. Visibility
        lives on the session row only, so this is one bounded row write.
        """

        normalized = str(origin_kind or "").strip().lower().replace("-", "_")
        if normalized not in ("hatch_automation", "test_or_canary"):
            return {"reclassified": False, "rows_changed": 0, "invalid_origin_kind": True}
        now = observed_at or datetime.now(UTC).isoformat()
        changed_rows = 0
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            current_source_commit_seq = self.connection.execute(
                "SELECT source_commit_seq FROM sessions WHERE session_id = ?",
                (str(session_id),),
            ).fetchone()
            stale_source_commit_seq = bool(
                current_source_commit_seq is not None and int(current_source_commit_seq["source_commit_seq"] or 0) > source_commit_seq
            )
            if not stale_source_commit_seq:
                cursor = self.connection.execute(
                    """
                    UPDATE sessions
                    SET hidden_from_default_timeline = 1,
                        test_scope_visible = 0,
                        source_commit_seq = MAX(source_commit_seq, ?)
                    WHERE session_id = ?
                      AND source_commit_seq <= ?
                      AND (COALESCE(hidden_from_default_timeline, 0) != 1
                           OR COALESCE(test_scope_visible, 0) != 0
                           OR source_commit_seq < ?)
                    """,
                    (source_commit_seq, str(session_id), source_commit_seq, source_commit_seq),
                )
                changed_rows += int(cursor.rowcount or 0)
            cursor = self.connection.execute(
                """
                UPDATE sessions
                SET origin_kind = ?
                WHERE session_id = ?
                  AND source_commit_seq <= ?
                  AND COALESCE(origin_kind, '') != ?
                """,
                (normalized, str(session_id), source_commit_seq, normalized),
            )
            changed_rows += int(cursor.rowcount or 0)
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {
            "reclassified": not stale_source_commit_seq,
            "rows_changed": changed_rows,
            "stale_source_commit_seq": stale_source_commit_seq,
            "observed_at": now,
        }

    def reconcile_session_visibility(
        self,
        *,
        session_id: str,
        system_hidden: bool,
        test_scope_visible: bool,
        user_hidden_from_timeline: bool,
        source_commit_seq: int,
    ) -> dict[str, object]:
        """Converge visibility metadata in the disposable search mirror."""

        target = int(system_hidden)
        changed_rows = 0
        self.connection.execute("BEGIN IMMEDIATE")
        try:
            cursor = self.connection.execute(
                """
                UPDATE sessions
                SET hidden_from_default_timeline = ?, test_scope_visible = ?, user_hidden_from_timeline = ?,
                    source_commit_seq = ?
                WHERE session_id = ?
                  AND source_commit_seq <= ?
                  AND (COALESCE(hidden_from_default_timeline, 0) != ?
                       OR COALESCE(test_scope_visible, 0) != ?
                       OR COALESCE(user_hidden_from_timeline, 0) != ?
                       OR source_commit_seq < ?)
                """,
                (
                    target,
                    int(test_scope_visible),
                    int(user_hidden_from_timeline),
                    source_commit_seq,
                    session_id,
                    source_commit_seq,
                    target,
                    int(test_scope_visible),
                    int(user_hidden_from_timeline),
                    source_commit_seq,
                ),
            )
            changed_rows += int(cursor.rowcount or 0)
            self.connection.execute("COMMIT")
        except BaseException:
            self.connection.execute("ROLLBACK")
            raise
        return {"reconciled": True, "rows_changed": changed_rows, "system_hidden": system_hidden}


def canonical_json(value: object) -> str:
    return json.dumps(value, sort_keys=True, separators=(",", ":"))


def object_set_hash(object_ids: list[str]) -> str:
    return _object_set_hash(object_ids)


def _object_set_hash(object_ids: list[str]) -> str:
    return hashlib.sha256(_OBJECT_SET_DOMAIN + "".join(sorted(object_ids)).encode("ascii")).hexdigest()


def _object_projection_hash(**value: object) -> str:
    """Hash immutable render payload, excluding recoverable semantic facts."""

    normalized = dict(value)
    records = normalized.get("records")
    if isinstance(records, list):
        normalized["records"] = [
            {key: field_value for key, field_value in record.items() if key not in ("interaction_kind", "tool_input_text")}
            if isinstance(record, dict)
            else record
            for record in records
        ]
    return hashlib.sha256(canonical_json(normalized).encode("utf-8")).hexdigest()


def _is_fts_indexable_event(*, role: str, interaction_kind: str | None, title_eligible: bool) -> bool:
    if interaction_kind in _NON_CONTENT_INTERACTION_KINDS:
        return False
    if interaction_kind in ("provider_system", "provider_reasoning") and role in ("user", "system"):
        return False
    if role == "user" and (not title_eligible or interaction_kind in _NON_USER_INTERACTION_KINDS):
        return False
    return True


def _fts_tool_text(tool_input_text: object, tool_output_text: object) -> str | None:
    inp = str(tool_input_text).strip() if isinstance(tool_input_text, str) and tool_input_text.strip() else ""
    out = str(tool_output_text).strip() if isinstance(tool_output_text, str) and tool_output_text.strip() else ""
    if out:
        encoded = out.encode("utf-8")
        if len(encoded) > _FTS_TOOL_OUTPUT_MAX_BYTES:
            out = encoded[:_FTS_TOOL_OUTPUT_MAX_BYTES].decode("utf-8", errors="ignore")
    if inp and out:
        return f"{inp}\n{out}"
    return inp or out or None


def _fts_query(raw: str) -> str:
    tokens = re.findall(r"\w+", raw, flags=re.UNICODE)
    if not tokens:
        return ""
    stripped = raw.strip()
    explicitly_quoted = len(stripped) >= 2 and stripped[0] == stripped[-1] and stripped[0] in {'"', "'"}
    compact_identifier = not any(character.isspace() for character in stripped)
    # Every token is quoted so FTS5 never reads user words as syntax: bare
    # uppercase AND, OR, NOT and NEAR are operators, and "NOT NULL" would
    # otherwise be a syntax error. ``\w`` never matches a double quote, so the
    # quoted strings need no escaping.
    if len(tokens) > 1 and (explicitly_quoted or compact_identifier):
        return '"' + " ".join(tokens) + '"'
    return " ".join(f'"{token}"' for token in tokens)


def _query_excerpt(value: object, query: str, *, limit: int = 24) -> str | None:
    if not isinstance(value, str):
        return None
    query_tokens = {_fold_token(token) for token in re.findall(r"\w+", query, flags=re.UNICODE)}
    spans = [match.span() for match in re.finditer(r"\w+", value, flags=re.UNICODE)]
    if not spans:
        return None
    tokens = [value[start:end] for start, end in spans]
    matches = [index for index, token in enumerate(tokens) if _fold_token(token) in query_tokens]
    start = 0
    if matches:
        starts = {max(0, min(len(tokens) - limit, match - limit // 2)) for match in matches}
        start = max(
            starts,
            key=lambda candidate: len({_fold_token(token) for token in tokens[candidate : candidate + limit]} & query_tokens),
        )
    end = min(len(tokens), start + limit)
    # Slice the original text so punctuation (paths, hyphenated names, code)
    # survives; only whitespace runs collapse.
    excerpt = " ".join(value[spans[start][0] : spans[end - 1][1]].split())
    return ("… " if start else "") + excerpt + (" …" if end < len(tokens) else "")


def _fold_token(value: str) -> str:
    return "".join(character for character in unicodedata.normalize("NFD", value.casefold()) if not unicodedata.combining(character))


def _embedding_source_order(rows, *, after: tuple | None, want: int) -> list[sqlite3.Row]:
    """Order rows, which arrive grouped by microsecond, by the projector's full tie-break.

    Rows inside one microsecond are sorted by machine, provider, source, epoch,
    position, subordinal and ordinal, and those at or before the cursor are
    dropped. Stops after the first complete group that reaches ``want`` rows.
    """

    def tie_break(row: sqlite3.Row) -> tuple:
        return (
            row["machine_id"],
            row["provider"],
            row["opaque_source_id"],
            row["source_epoch"],
            row["source_position"],
            row["event_subordinal"],
            row["record_ordinal"],
        )

    def settle(group: list[sqlite3.Row]) -> list[sqlite3.Row]:
        group.sort(key=tie_break)
        if after is None or group[0]["order_time_us"] != after[0]:
            return group
        return [row for row in group if tie_break(row) > tuple(after[1:])]

    selected: list[sqlite3.Row] = []
    group: list[sqlite3.Row] = []
    for row in rows:
        if group and row["order_time_us"] != group[0]["order_time_us"]:
            selected.extend(settle(group))
            group = []
            if len(selected) >= want:
                return selected[:want]
        group.append(row)
    if group:
        selected.extend(settle(group))
    return selected[:want]


def _bounded_worklog_content(value: str) -> str:
    encoded = value.encode("utf-8")
    if len(encoded) <= _WORKLOG_EVENT_CONTENT_BYTES:
        return value
    marker = _WORKLOG_TRUNCATION_MARKER.encode("utf-8")
    prefix = encoded[: _WORKLOG_EVENT_CONTENT_BYTES - len(marker)].decode("utf-8", "ignore")
    return prefix + _WORKLOG_TRUNCATION_MARKER


def _bounded_recall_context(
    rows: list[dict[str, Any]],
    *,
    max_content_bytes: int,
    anchor_event_id: int,
) -> tuple[list[dict[str, Any]], bool, bool]:
    """Apply one predictable cap to each raw turn; the route bounds the total."""

    bounded: list[dict[str, Any]] = []
    any_truncated = False
    anchor_seen = False
    for row in rows:
        content = row.get("content_text")
        if not isinstance(content, str):
            continue
        # Hydration caps before it charges the page budget. Keep the original
        # byte count so the wire contract remains honest after that first cap.
        full_bytes = row.get("content_text_full_bytes")
        if isinstance(full_bytes, int) and full_bytes > len(content.encode("utf-8")):
            marker = _RECALL_TRUNCATION_MARKER.encode("utf-8")
            prefix = content.encode("utf-8")[: max(0, max_content_bytes - len(marker))].decode("utf-8", "ignore")
            returned = prefix + (_RECALL_TRUNCATION_MARKER if max_content_bytes > len(marker) else "")
            truncated = True
        else:
            returned, truncated, full_bytes = _truncate_utf8(content, max_bytes=max_content_bytes)
        # RecallContextTurn deliberately has no tool-output field. Keep this
        # whitelist aligned with its strict response model.
        item = {
            key: row[key]
            for key in ("search_event_id", "event_id", "source_object_id", "record_ordinal", "order_time_us", "role", "tool_name")
            if key in row
        }
        item["content_text"] = returned
        anchor_seen |= item.get("search_event_id") == anchor_event_id
        if truncated:
            item["content_text_truncated"] = True
            item["content_text_full_bytes"] = full_bytes
            any_truncated = True
        bounded.append(item)
    return bounded, any_truncated, anchor_seen


def _truncate_utf8(value: str, *, max_bytes: int) -> tuple[str, bool, int]:
    encoded = value.encode("utf-8")
    full_bytes = len(encoded)
    if full_bytes <= max_bytes:
        return value, False, full_bytes
    marker = _RECALL_TRUNCATION_MARKER.encode("utf-8")
    if max_bytes <= len(marker):
        return encoded[:max_bytes].decode("utf-8", "ignore"), True, full_bytes
    prefix = encoded[: max_bytes - len(marker)].decode("utf-8", "ignore")
    return prefix + _RECALL_TRUNCATION_MARKER, True, full_bytes


def _bounded_worklog_page(rows: list[sqlite3.Row | dict[str, Any]], *, limit: int, cursor_builder) -> dict[str, object]:
    items: list[dict[str, Any]] = []
    encoded_bytes = 0
    for row in rows[:limit]:
        item = dict(row)
        item_bytes = len(canonical_json(item).encode("utf-8"))
        if encoded_bytes + item_bytes > _WORKLOG_PAGE_BYTES:
            if not items:
                raise WorklogPageTooLarge("one normalized worklog record exceeds the RPC page budget")
            break
        items.append(item)
        encoded_bytes += item_bytes
    has_more = len(items) < len(rows)
    return {
        "items": items,
        "has_more": has_more,
        "next_cursor": cursor_builder(items[-1]) if has_more and items else None,
        "page_bytes": encoded_bytes,
    }


def _bounded_snapshot_page(items: list[dict[str, Any]], *, offset: int, limit: int) -> dict[str, object]:
    if not 0 <= offset <= len(items):
        raise WorklogSnapshotError("invalid_snapshot", "worklog snapshot offset is invalid")
    page: list[dict[str, Any]] = []
    encoded_bytes = 0
    for item in items[offset : offset + limit]:
        item_bytes = len(canonical_json(item).encode("utf-8"))
        if encoded_bytes + item_bytes > _WORKLOG_PAGE_BYTES:
            if not page:
                raise WorklogPageTooLarge("one normalized worklog record exceeds the RPC page budget")
            break
        page.append(item)
        encoded_bytes += item_bytes
    next_offset = offset + len(page)
    return {
        "items": page,
        "has_more": next_offset < len(items),
        "next_offset": next_offset if next_offset < len(items) else None,
        "page_bytes": encoded_bytes,
    }


def _session_cursor(row: dict[str, Any]) -> dict[str, object]:
    return {
        "first_order_us": int(row["first_order_us"]),
        "started_at": str(row["started_at"]),
        "session_id": str(row["session_id"]),
    }


def _event_cursor(row: dict[str, Any]) -> dict[str, object]:
    return {"search_event_id": int(row["search_event_id"])}


__all__ = [
    "SCHEMA_GENERATION",
    "SCHEMA_VERSION",
    "SearchStore",
    "WorklogPageTooLarge",
    "WorklogSnapshotError",
    "canonical_json",
    "object_set_hash",
    "open_search_database",
]
