"""The resident vector index: one matrix, owned by the daemon, read by every worker.

The old SQL query path rebuilt this on every request — SELECT every
matching row, `np.frombuffer` each blob, `np.vstack` 85 MB — measured at
0.57-0.66s per query against a memory-bandwidth floor near 10ms. The vectors
change a few times a minute and were being reconstructed thousands of times.

Two things about searchd's shape decide this design:

- It runs **one writer store and a pool of independent read workers**, each with
  its own SQLite connection and its own ``SearchStore``
  (``searchd/server.py:87-97``, ``305-311``). So the index cannot hang off a
  store: it would be duplicated per reader and no reader would ever observe a
  write. It is owned by the daemon and shared.
- Writes are UPSERTs with ordinal pruning, and sessions get deleted outright.
  It is not append-only, so slots are reused and removals must actually remove.

Readers never take a lock. The writer publishes an immutable snapshot and swaps
one reference; a reader that grabbed the previous snapshot keeps scanning a
consistent matrix rather than one being mutated underneath it. Torn reads of a
single row would be silent and produce a plausible wrong score, which is the
failure mode this whole subsystem keeps having.

Filters are applied **before** top-k, not after. The retired SQL query scopes
by owner, project, provider, environment, device identity and recency through
`sessions`; selecting a global top-k and filtering
it afterwards returns a different, silently smaller answer.
"""

from __future__ import annotations

import threading
from dataclasses import dataclass
from dataclasses import replace

import numpy as np

# How much deeper than `limit` to scan before collapsing duplicate episode text.
# Bounded because the scan is over already-filtered candidates and the whole
# point is to avoid paying for a full sort.
_DEDUPE_OVERFETCH = 4


class ResidentIndexIntegrityError(RuntimeError):
    """A failed update left the resident snapshot unsafe to serve."""


# Values `_build` writes into unused capacity; `_grow` must pad identically.
_TAIL_DEFAULTS = {
    "session_ids": None,
    "episode_ordinals": -1,
    "generation_ids": None,
    "revisions": -1,
    "start_order_times": -1,
    "event_index_starts": -1,
    "event_index_ends": -1,
    "owner_ids": None,
    "device_ids": None,
    "projects": "",
    "providers": "",
    "environments": "",
    "hidden_from_default_timeline": False,
    "test_scope_visible": False,
    "user_hidden_from_timeline": False,
    "tombstoned": False,
    "started_ats": "",
    "content_hashes": None,
    "active": False,
}


@dataclass(frozen=True)
class _Snapshot:
    """One consistent view. Never mutated after publication."""

    vectors: np.ndarray  # (N, D) float32, L2-normalized
    session_ids: np.ndarray  # (N,) object
    episode_ordinals: np.ndarray  # (N,) int64
    generation_ids: np.ndarray  # (N,) object
    revisions: np.ndarray  # (N,) int64
    start_order_times: np.ndarray  # (N,) int64, -1 when absent
    event_index_starts: np.ndarray  # (N,) int64, -1 when absent
    event_index_ends: np.ndarray  # (N,) int64, -1 when absent
    owner_ids: np.ndarray  # (N,) object
    device_ids: np.ndarray  # (N,) object; canonical device, or storage fallback
    projects: np.ndarray  # (N,) object
    providers: np.ndarray  # (N,) object
    environments: np.ndarray  # (N,) object
    hidden_from_default_timeline: np.ndarray  # (N,) bool
    test_scope_visible: np.ndarray  # (N,) bool
    user_hidden_from_timeline: np.ndarray  # (N,) bool
    tombstoned: np.ndarray  # (N,) bool
    started_ats: np.ndarray  # (N,) object
    content_hashes: np.ndarray  # (N,) object
    active: np.ndarray  # (capacity,) bool
    count: int

    @property
    def size(self) -> int:
        return self.count


@dataclass(frozen=True)
class EmbeddingCoverage:
    """Two independent facts about the resident index, deliberately not merged.

    ``integrity_ready`` is about correctness: every resident vector is finite,
    unit-normalized, locatable, and contiguous within its session. It gates
    serving, because a corrupt vector scores against every query and ranks
    rather than fails.

    ``complete`` is about freshness: every session catalogd expects has a
    publication here. It does NOT gate serving. Merging the two into one
    ``ready`` flag meant a single session mid-projection was reported the same
    way as a corrupt corpus, and refused every query for the other 23,000.
    """

    integrity_ready: bool
    complete: bool
    expected_sessions: int
    published_sessions: int
    expected_episodes: int
    current_episodes: int
    invalid_vectors: int
    unnormalized_vectors: int
    unlocatable_episodes: int
    episode_count_mismatches: int
    missing_session_ids: tuple[str, ...]
    stale: bool = False

    def as_dict(self) -> dict[str, object]:
        payload: dict[str, object] = {
            "integrity_ready": self.integrity_ready,
            "complete": self.complete,
            "unpublished_sessions": max(0, self.expected_sessions - self.published_sessions),
            "expected_sessions": self.expected_sessions,
            "published_sessions": self.published_sessions,
            "expected_episodes": self.expected_episodes,
            "current_episodes": self.current_episodes,
            "invalid_vectors": self.invalid_vectors,
            "unnormalized_vectors": self.unnormalized_vectors,
            "unlocatable_episodes": self.unlocatable_episodes,
            "episode_count_mismatches": self.episode_count_mismatches,
            "missing_session_ids": list(self.missing_session_ids),
            "stale": self.stale,
        }
        return payload


_EMPTY = _Snapshot(
    vectors=np.zeros((0, 0), dtype="float32"),
    **{
        name: np.array([], dtype=dtype)
        for name, dtype in (
            ("session_ids", object),
            ("episode_ordinals", "int64"),
            ("generation_ids", object),
            ("revisions", "int64"),
            ("start_order_times", "int64"),
            ("event_index_starts", "int64"),
            ("event_index_ends", "int64"),
            ("owner_ids", object),
            ("device_ids", object),
            ("projects", object),
            ("providers", object),
            ("environments", object),
            ("hidden_from_default_timeline", bool),
            ("test_scope_visible", bool),
            ("user_hidden_from_timeline", bool),
            ("tombstoned", bool),
            ("started_ats", object),
            ("content_hashes", object),
            ("active", bool),
        )
    },
    count=0,
)


class ResidentEpisodeIndex:
    """Resident vectors for one embedding space, rebuilt from SQLite on demand.

    SQLite remains the store of record. This is a derived cache that can always
    be discarded and rebuilt, which is also the crash-recovery story: if the
    process dies between the SQLite commit and the in-memory update, the next
    load reads the committed truth.
    """

    def __init__(self, *, model: str, dims: int) -> None:
        self._model = model
        self._dims = dims
        self._snapshot = _EMPTY
        self._loaded = False
        self._coverage = EmbeddingCoverage(
            integrity_ready=False,
            complete=False,
            expected_sessions=0,
            published_sessions=0,
            expected_episodes=0,
            current_episodes=0,
            invalid_vectors=0,
            unnormalized_vectors=0,
            unlocatable_episodes=0,
            episode_count_mismatches=0,
            missing_session_ids=(),
        )
        self._blocking_session_ids: frozenset[str] = frozenset()
        self._nonrelational_blocking_session_ids: frozenset[str] = frozenset()
        self._write_lock = threading.RLock()
        self._slots: dict[tuple[str, int], int] = {}
        self._session_slots: dict[str, set[int]] = {}
        self._session_checks: dict[str, tuple[int, int, int, bool]] = {}
        self._published_expected: dict[str, int] = {}
        self._missing_sessions: set[str] = set()
        self._total_expected_episodes: int = 0

    @property
    def ready(self) -> bool:
        """False until the first load completes.

        searchd must not report itself ready while this is False, or a semantic
        query observes an empty index and returns an empty success — which reads
        exactly like an honest miss.
        """

        return self._loaded

    @property
    def size(self) -> int:
        return self._snapshot.size

    @property
    def coverage(self) -> EmbeddingCoverage:
        return self._coverage

    @property
    def blocking_session_ids(self) -> frozenset[str]:
        """Sessions that prevented the last full coverage validation."""

        return self._blocking_session_ids

    @property
    def nonrelational_blocking_session_ids(self) -> frozenset[str]:
        """Blockers the relational completeness precheck cannot detect.

        Blob shape, locators, counts, ordinals, and publications are visible to
        SQLite. Floating-point finiteness and normalization require decoding
        the matrix, so only those failures may safely suppress a rebuild after
        the relational precheck reports a complete candidate.
        """

        return self._nonrelational_blocking_session_ids

    @property
    def model(self) -> str:
        return self._model

    @property
    def dims(self) -> int:
        return self._dims

    def invalidate(self, *, allow_stale_reads: bool = True) -> None:
        """Mark the last validated snapshot stale while a refresh is pending.

        A defective snapshot remains unservable. Once a snapshot has passed
        every resident integrity invariant, keep it readable and let the caller
        see `stale`; the next successful ``load`` atomically replaces both the
        matrix and its coverage proof. Staleness is reported, never silently
        served as current.
        """

        with self._write_lock:
            self._coverage = replace(
                self._coverage,
                integrity_ready=self._coverage.integrity_ready if allow_stale_reads else False,
                stale=True,
            )

    def load(self, connection) -> None:
        """Build the snapshot from SQLite. Called on the writer thread."""

        publications = connection.execute(
            """
            SELECT s.session_id, p.expected_episode_count
            FROM sessions s
            LEFT JOIN embedding_publications p
              ON p.session_id = s.session_id
             AND p.model = ?
             AND p.dims = ?
             AND p.generation_id = s.generation_id
             AND p.revision = s.indexed_through
            WHERE s.generation_id != ''
            ORDER BY s.session_id ASC
            """,
            (self._model, self._dims),
        ).fetchall()
        rows = connection.execute(
            """
            SELECT e.session_id, e.episode_ordinal, e.generation_id, e.revision, e.embedding,
                   e.start_order_time_us, e.event_index_start, e.event_index_end,
                   e.owner_id,
                   COALESCE(s.device_id, (
                       SELECT o2.machine_id FROM objects o2
                       WHERE o2.sid = s.sid AND o2.generation_id = s.generation_id
                       ORDER BY o2.oid ASC LIMIT 1
                   )) AS device_id,
                   e.content_hash, s.project, s.provider, s.environment, s.started_at,
                   s.hidden_from_default_timeline, s.test_scope_visible, s.user_hidden_from_timeline,
                   s.tombstoned
            FROM episode_embeddings e
            JOIN sessions s
              ON s.session_id = e.session_id
             -- Fenced on the published generation. Joining by session alone
             -- lets a vector from a superseded generation occupy top-k and then
             -- fail to hydrate, which hides the current generation's vector
             -- behind a hit that cannot produce evidence.
             AND s.generation_id = e.generation_id
             AND s.indexed_through = e.revision
            WHERE e.model = ? AND e.dims = ?
            ORDER BY e.session_id ASC, e.episode_ordinal ASC
            """,
            (self._model, self._dims),
        ).fetchall()
        valid_rows, coverage, blocking_session_ids, nonrelational_blocking_session_ids = self._validate_coverage(publications, rows)
        published_expected: dict[str, int] = {}
        missing_sessions: set[str] = set()
        for pub in publications:
            sid = str(pub["session_id"])
            expected_count = pub["expected_episode_count"]
            if expected_count is None:
                missing_sessions.add(sid)
            else:
                published_expected[sid] = int(expected_count)
        with self._write_lock:
            self._snapshot = self._build(valid_rows)
            self._slots = {(str(row["session_id"]), int(row["episode_ordinal"])): slot for slot, row in enumerate(valid_rows)}
            self._session_slots = {}
            for slot, row in enumerate(valid_rows):
                self._session_slots.setdefault(str(row["session_id"]), set()).add(slot)
            self._session_checks = {}
            self._published_expected = published_expected
            self._missing_sessions = missing_sessions
            self._total_expected_episodes = sum(published_expected.values())
            self._coverage = coverage
            self._blocking_session_ids = blocking_session_ids
            self._nonrelational_blocking_session_ids = nonrelational_blocking_session_ids
            self._loaded = True

    def sync_session_publication(self, connection, session_id: str) -> None:
        """Keep incremental publication counters exact after a non-refreshing session mutation."""

        if not self._loaded:
            return
        pub = connection.execute(
            """SELECT s.session_id, p.expected_episode_count FROM sessions s
                 LEFT JOIN embedding_publications p ON p.session_id=s.session_id
                  AND p.model=? AND p.dims=? AND p.generation_id=s.generation_id
                  AND p.revision=s.indexed_through WHERE s.session_id=? AND s.generation_id != ''""",
            (self._model, self._dims, session_id),
        ).fetchone()
        with self._write_lock:
            self._apply_session_publication_locked(session_id, pub)

    def _apply_session_publication_locked(self, session_id: str, pub) -> None:
        prev = self._published_expected.pop(session_id, None)
        if prev is not None:
            self._total_expected_episodes -= prev
        self._missing_sessions.discard(session_id)
        if pub is None:
            return
        expected_count = pub["expected_episode_count"]
        if expected_count is None:
            self._missing_sessions.add(session_id)
        else:
            count = int(expected_count)
            self._published_expected[session_id] = count
            self._total_expected_episodes += count

    def refresh_session(self, connection, session_id: str) -> None:
        """Apply one committed session's vectors and filter metadata in place.

        Queries hold ``_write_lock`` from filter construction through scoring and
        result capture.  A writer therefore cannot replace a reused slot's
        vector before its metadata (or vice versa) is observed by a reader.
        The slab is intentionally mutable only behind that lock; the full load
        path remains the recovery mechanism for any failed incremental apply.
        """

        rows = connection.execute(
            """
            SELECT e.session_id, e.episode_ordinal, e.generation_id, e.revision, e.embedding,
                   e.start_order_time_us, e.event_index_start, e.event_index_end,
                   e.owner_id,
                   COALESCE(s.device_id, (
                       SELECT o2.machine_id FROM objects o2
                       WHERE o2.sid = s.sid AND o2.generation_id = s.generation_id
                       ORDER BY o2.oid ASC LIMIT 1
                   )) AS device_id,
                   e.content_hash, s.project, s.provider, s.environment, s.started_at,
                   s.hidden_from_default_timeline, s.test_scope_visible, s.user_hidden_from_timeline,
                   s.tombstoned
            FROM episode_embeddings e JOIN sessions s
              ON s.session_id = e.session_id
             AND s.generation_id = e.generation_id AND s.indexed_through = e.revision
            WHERE e.model = ? AND e.dims = ? AND s.session_id = ?
            ORDER BY e.episode_ordinal ASC
            """,
            (self._model, self._dims, session_id),
        ).fetchall()
        publications = connection.execute(
            """SELECT s.session_id, p.expected_episode_count FROM sessions s
                 LEFT JOIN embedding_publications p ON p.session_id=s.session_id
                  AND p.model=? AND p.dims=? AND p.generation_id=s.generation_id
                  AND p.revision=s.indexed_through WHERE s.session_id=? AND s.generation_id != ''""",
            (self._model, self._dims, session_id),
        ).fetchall()
        valid_rows, session_coverage, _, _ = self._validate_coverage(publications, rows)
        if not session_coverage.integrity_ready:
            raise ValueError("committed session has invalid resident embedding rows")
        # A count of the sessions table (a few ms) instead of a full-table
        # LEFT JOIN scan on every single session refresh (which took 14-60 s per
        # session and timed out embedding writes).
        expected_sessions = int(connection.execute("SELECT COUNT(*) FROM sessions WHERE generation_id != ''").fetchone()[0])
        pub_row = publications[0] if publications else None
        with self._write_lock:
            self._apply_session_publication_locked(session_id, pub_row)
            counts_in_sync = len(self._published_expected) + len(self._missing_sessions) == expected_sessions
            if counts_in_sync:
                published_sessions = len(self._published_expected)
                expected_episodes = self._total_expected_episodes
                missing_session_ids = tuple(sorted(self._missing_sessions)[:20])
            else:
                published_sessions = None
                expected_episodes = None
                missing_session_ids = None
        if not counts_in_sync:
            summary = connection.execute(
                """SELECT COUNT(*) AS sessions, COUNT(p.session_id) AS published,
                          COALESCE(SUM(p.expected_episode_count), 0) AS expected
                     FROM sessions s LEFT JOIN embedding_publications p
                       ON p.session_id=s.session_id AND p.model=? AND p.dims=?
                      AND p.generation_id=s.generation_id AND p.revision=s.indexed_through
                    WHERE s.generation_id != ''""",
                (self._model, self._dims),
            ).fetchone()
            expected_sessions = int(summary["sessions"])
            published_sessions = int(summary["published"])
            expected_episodes = int(summary["expected"])
            missing_session_ids = (
                tuple(
                    str(row["session_id"])
                    for row in connection.execute(
                        """SELECT s.session_id FROM sessions s
                             LEFT JOIN embedding_publications p
                               ON p.session_id=s.session_id AND p.model=? AND p.dims=?
                              AND p.generation_id=s.generation_id AND p.revision=s.indexed_through
                            WHERE s.generation_id != '' AND p.session_id IS NULL ORDER BY s.session_id ASC LIMIT 20""",
                        (self._model, self._dims),
                    ).fetchall()
                )
                if published_sessions < expected_sessions
                else ()
            )
        assert published_sessions is not None and expected_episodes is not None and missing_session_ids is not None
        with self._write_lock:
            try:
                snapshot = self._snapshot
                old_slots = set(self._session_slots.get(session_id, ()))
                free_indices = np.flatnonzero(~snapshot.active)
                # Write replacement rows into currently inactive slots BEFORE
                # flipping any active bit or touching old_slots, so a mid-write
                # failure leaves self._snapshot completely untouched without
                # copying a 100 MB+ matrix on every steady-state refresh.
                if len(valid_rows) > free_indices.size:
                    snapshot = self._grow(snapshot, snapshot.count + len(valid_rows))
                    free_indices = np.flatnonzero(~snapshot.active)
                new_slot_list: list[tuple[int, object]] = []
                for slot_idx, row in zip(free_indices[: len(valid_rows)].tolist(), valid_rows, strict=True):
                    self._write_slot(snapshot, slot_idx, row)
                    new_slot_list.append((slot_idx, row))
                for slot in old_slots:
                    snapshot.active[slot] = False
                    self._slots.pop((str(snapshot.session_ids[slot]), int(snapshot.episode_ordinals[slot])), None)
                self._session_slots.pop(session_id, None)
                new_slots: set[int] = set()
                for slot, row in new_slot_list:
                    snapshot.active[slot] = True
                    self._slots[(str(row["session_id"]), int(row["episode_ordinal"]))] = slot
                    new_slots.add(slot)
                if new_slots:
                    self._session_slots[session_id] = new_slots
                post_update_count = snapshot.count + len(valid_rows) - len(old_slots)
                snapshot = replace(snapshot, count=post_update_count)
                coverage = replace(
                    self._coverage,
                    complete=expected_sessions == published_sessions and snapshot.count == expected_episodes,
                    expected_sessions=expected_sessions,
                    published_sessions=published_sessions,
                    expected_episodes=expected_episodes,
                    current_episodes=snapshot.count,
                    missing_session_ids=missing_session_ids,
                    stale=False,
                )
                self._snapshot = snapshot
                self._coverage = coverage
            except BaseException:
                self._coverage = replace(self._coverage, integrity_ready=False, stale=True)
                raise

    def _grow(self, snapshot: _Snapshot, minimum_count: int) -> _Snapshot:
        capacity = max(snapshot.vectors.shape[0] * 2, minimum_count, 8)
        vectors = np.empty((capacity, self._dims), dtype="float32")
        if snapshot.vectors.shape[1] == self._dims:
            vectors[: snapshot.vectors.shape[0]] = snapshot.vectors
        values = {"vectors": vectors, "count": snapshot.count}
        for name in _Snapshot.__dataclass_fields__:
            if name in values or name == "vectors":
                continue
            source = getattr(snapshot, name)
            grown = np.empty(capacity, dtype=source.dtype)
            grown[: source.shape[0]] = source
            # Pad exactly like `_build`: filters compare the whole array, so an
            # unset object slot (None) would break `started_ats >= since_iso`.
            grown[source.shape[0] :] = _TAIL_DEFAULTS[name]
            values[name] = grown
        return _Snapshot(**values)

    @staticmethod
    def _write_slot(snapshot: _Snapshot, slot: int, row) -> None:
        snapshot.vectors[slot] = np.frombuffer(row["embedding"], dtype="float32", count=snapshot.vectors.shape[1])
        for field, key, missing in (
            ("session_ids", "session_id", None),
            ("episode_ordinals", "episode_ordinal", -1),
            ("generation_ids", "generation_id", None),
            ("revisions", "revision", -1),
            ("start_order_times", "start_order_time_us", -1),
            ("event_index_starts", "event_index_start", -1),
            ("event_index_ends", "event_index_end", -1),
            ("owner_ids", "owner_id", None),
            ("device_ids", "device_id", None),
            ("projects", "project", ""),
            ("providers", "provider", ""),
            ("environments", "environment", ""),
            ("hidden_from_default_timeline", "hidden_from_default_timeline", False),
            ("test_scope_visible", "test_scope_visible", False),
            ("user_hidden_from_timeline", "user_hidden_from_timeline", False),
            ("tombstoned", "tombstoned", False),
            ("started_ats", "started_at", ""),
            ("content_hashes", "content_hash", None),
        ):
            getattr(snapshot, field)[slot] = row[key] if row[key] is not None else missing

    def _validate_coverage(self, publications, rows) -> tuple[list, EmbeddingCoverage, frozenset[str], frozenset[str]]:
        expected_by_session = {
            str(row["session_id"]): int(row["expected_episode_count"]) for row in publications if row["expected_episode_count"] is not None
        }
        missing_sessions = tuple(str(row["session_id"]) for row in publications if row["expected_episode_count"] is None)
        ordinals_by_session: dict[str, set[int]] = {}
        valid_rows = []
        invalid_vectors = 0
        unnormalized_vectors = 0
        unlocatable_episodes = 0
        blocking_session_ids = set(missing_sessions)
        nonrelational_blocking_session_ids: set[str] = set()
        for row in rows:
            session_id = str(row["session_id"])
            ordinals_by_session.setdefault(session_id, set()).add(int(row["episode_ordinal"]))
            payload = row["embedding"]
            if not isinstance(payload, bytes) or len(payload) != self._dims * 4:
                invalid_vectors += 1
                blocking_session_ids.add(session_id)
                continue
            vector = np.frombuffer(payload, dtype="float32", count=self._dims)
            if not np.isfinite(vector).all() or float(np.linalg.norm(vector)) <= 1e-6:
                invalid_vectors += 1
                blocking_session_ids.add(session_id)
                nonrelational_blocking_session_ids.add(session_id)
                continue
            if not np.isclose(float(np.linalg.norm(vector)), 1.0, rtol=1e-4, atol=1e-4):
                unnormalized_vectors += 1
                blocking_session_ids.add(session_id)
                nonrelational_blocking_session_ids.add(session_id)
                continue
            if row["start_order_time_us"] is None:
                unlocatable_episodes += 1
                blocking_session_ids.add(session_id)
                continue
            valid_rows.append(row)

        count_mismatches = 0
        for session_id, expected_count in expected_by_session.items():
            if ordinals_by_session.get(session_id, set()) != set(range(expected_count)):
                count_mismatches += 1
                blocking_session_ids.add(session_id)
        expected_episodes = sum(expected_by_session.values())
        current_episodes = len(rows)
        integrity_ready = invalid_vectors == 0 and unnormalized_vectors == 0 and unlocatable_episodes == 0 and count_mismatches == 0
        complete = len(publications) == len(expected_by_session) and current_episodes == expected_episodes
        return (
            valid_rows,
            EmbeddingCoverage(
                integrity_ready=integrity_ready,
                complete=complete,
                expected_sessions=len(publications),
                published_sessions=len(expected_by_session),
                expected_episodes=expected_episodes,
                current_episodes=current_episodes,
                invalid_vectors=invalid_vectors,
                unnormalized_vectors=unnormalized_vectors,
                unlocatable_episodes=unlocatable_episodes,
                episode_count_mismatches=count_mismatches,
                missing_session_ids=missing_sessions[:20],
            ),
            frozenset(blocking_session_ids),
            frozenset(nonrelational_blocking_session_ids),
        )

    def _build(self, rows) -> _Snapshot:
        count = len(rows)
        if count == 0:
            return _EMPTY
        capacity = max(count + max(8, count // 2), 8)
        vectors = np.empty((capacity, self._dims), dtype="float32")
        for index, row in enumerate(rows):
            vectors[index] = np.frombuffer(row["embedding"], dtype="float32", count=self._dims)
        # Coverage validation proved these are finite unit vectors. Do not
        # normalize malformed stored data here: repairing it during load would
        # hide a broken projector behind plausible scores.

        def column(key, dtype, missing=None):
            values = np.empty(capacity, dtype=dtype)
            values[:count] = [(row[key] if row[key] is not None else missing) for row in rows]
            if dtype is object:
                values[count:] = missing
            else:
                values[count:] = missing
            return values

        return _Snapshot(
            vectors=vectors,
            session_ids=column("session_id", object),
            episode_ordinals=column("episode_ordinal", "int64", -1),
            generation_ids=column("generation_id", object),
            revisions=column("revision", "int64", -1),
            start_order_times=column("start_order_time_us", "int64", -1),
            event_index_starts=column("event_index_start", "int64", -1),
            event_index_ends=column("event_index_end", "int64", -1),
            owner_ids=column("owner_id", object),
            device_ids=column("device_id", object),
            projects=column("project", object, ""),
            providers=column("provider", object, ""),
            environments=column("environment", object, ""),
            hidden_from_default_timeline=column("hidden_from_default_timeline", bool, False),
            test_scope_visible=column("test_scope_visible", bool, False),
            user_hidden_from_timeline=column("user_hidden_from_timeline", bool, False),
            tombstoned=column("tombstoned", bool, False),
            started_ats=column("started_at", object, ""),
            content_hashes=column("content_hash", object),
            active=np.array([True] * count + [False] * (capacity - count), dtype=bool),
            count=count,
        )

    def search(
        self,
        query: np.ndarray,
        *,
        owner_id: str,
        device_id: str | None = None,
        limit: int,
        project: str | None = None,
        provider: str | None = None,
        environment: str | None = None,
        exclude_environments: list[str] | None = None,
        since_iso: str | None = None,
        include_origin_hidden: bool = False,
        include_test: bool = False,
        require_integrity: bool = False,
    ) -> list[dict[str, object]]:
        with self._write_lock:
            snapshot = self._snapshot
            if not self._loaded:
                raise RuntimeError("resident episode index is not loaded")
            if require_integrity and not self._coverage.integrity_ready:
                raise ResidentIndexIntegrityError("resident episode index is not integrity-ready")
            if snapshot.size == 0:
                return []

            keep = snapshot.active & (snapshot.owner_ids == owner_id)
            if device_id is not None:
                keep &= snapshot.device_ids == device_id
            if not include_origin_hidden:
                keep &= ~snapshot.hidden_from_default_timeline | (include_test & snapshot.test_scope_visible)
            keep &= ~snapshot.user_hidden_from_timeline
            keep &= ~snapshot.tombstoned
            if project:
                keep &= snapshot.projects == project
            if provider:
                keep &= snapshot.providers == provider
            if environment:
                keep &= snapshot.environments == environment
            if exclude_environments:
                for excluded_environment in exclude_environments:
                    keep &= snapshot.environments != excluded_environment
            if since_iso:
                # started_at is an ISO-8601 string in a fixed format, so lexical
                # comparison is chronological and avoids parsing 83k timestamps.
                keep &= snapshot.started_ats >= since_iso

            candidates = np.flatnonzero(keep)
            if candidates.size == 0:
                return []

            vector = np.asarray(query, dtype="float32").reshape(-1)
            if vector.shape != (self._dims,) or not np.isfinite(vector).all():
                raise ValueError(f"query vector must contain exactly {self._dims} finite dimensions")
            norm = float(np.linalg.norm(vector))
            if norm <= 1e-6:
                raise ValueError("query vector must be nonzero")
            vector = vector / norm
            scores = snapshot.vectors[candidates] @ vector

            # Over-fetch, then collapse identical episode text. Agents share a lot of
            # boilerplate -- injected instruction files, repeated preambles, the same
            # generated scaffolding -- so one phrase can be byte-identical across
            # dozens of unrelated sessions. Those episodes embed to the same vector
            # and score identically, and a query that grazes them fills top-k with
            # copies of one passage while the results that would actually answer it
            # sit just below the cut.
            take = min(limit * _DEDUPE_OVERFETCH, candidates.size)
            # argpartition is O(n); a full sort of 83k scores to take 30 is waste.
            top = np.argpartition(-scores, take - 1)[:take] if take < scores.size else np.arange(scores.size)
            top = top[np.argsort(-scores[top])]

            results = []
            seen_content: set[str] = set()
            for position in top:
                index = candidates[position]
                content_hash = snapshot.content_hashes[index]
                # Keep the best-scoring occurrence. Ties break on the sort above, so
                # a repeated query cannot reorder its own results.
                if content_hash is not None:
                    if content_hash in seen_content:
                        continue
                    seen_content.add(str(content_hash))
                start = int(snapshot.start_order_times[index])
                results.append(
                    {
                        "session_id": str(snapshot.session_ids[index]),
                        "episode_ordinal": int(snapshot.episode_ordinals[index]),
                        "score": float(scores[position]),
                        "event_index_start": int(snapshot.event_index_starts[index]),
                        "event_index_end": int(snapshot.event_index_ends[index]),
                        "generation_id": str(snapshot.generation_ids[index]),
                        "start_order_time_us": None if start < 0 else start,
                        "device_id": str(snapshot.device_ids[index]) if snapshot.device_ids[index] is not None else None,
                        "project": str(snapshot.projects[index]) or None,
                        "provider": str(snapshot.providers[index]) or None,
                        "started_at": str(snapshot.started_ats[index]) or None,
                    }
                )
                if len(results) >= limit:
                    break
            return results
