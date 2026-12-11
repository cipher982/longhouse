"""Unix-socket daemon that exclusively owns the disposable search database."""

from __future__ import annotations

import asyncio
import base64
import fcntl
import logging
import os
import re
import sqlite3
import stat
import time
from concurrent.futures import ThreadPoolExecutor
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from uuid import UUID

import numpy as np

from zerg.catalogd.protocol import CatalogRpcError
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.protocol import ProtocolError
from zerg.catalogd.protocol import read_frame
from zerg.catalogd.protocol import write_frame
from zerg.embedding_space import ACTIVE_EMBEDDING_DIMS
from zerg.embedding_space import ACTIVE_EMBEDDING_MODEL
from zerg.searchd import io_meter
from zerg.searchd.dense_index import ResidentEpisodeIndex
from zerg.searchd.dense_index import ResidentIndexIntegrityError
from zerg.searchd.store import _FTS_TABLES
from zerg.searchd.store import SearchStore
from zerg.searchd.store import WorklogPageTooLarge
from zerg.searchd.store import WorklogSnapshotError
from zerg.searchd.store import open_search_database
from zerg.searchd.store import open_search_read_database

_HASH = re.compile(r"[0-9a-f]{64}\Z")
_PROVIDER = re.compile(r"[a-z0-9][a-z0-9_-]{0,31}\Z")
_ROLES = {"user", "assistant", "tool", "system"}
logger = logging.getLogger(__name__)

_DENSE_REFRESH_COALESCE_SECONDS = 0.01
# A deploy starts the new container's searchd while the old container's searchd
# is still shutting down: it closes its socket first and releases the database
# lock last, and its supervisor SIGKILLs it 5 s after SIGTERM, which releases the
# lock at the latest. The new searchd waits that out instead of exiting and being
# restarted. 15 s is three times the 5 s bound; an owner still holding the lock
# after that is not leaving, and startup fails as before.
OWNER_RELEASE_WAIT_SECONDS = 15.0
_OWNER_RELEASE_POLL_SECONDS = 0.05


class _ReadDeadlineExceeded(RuntimeError):
    pass


class _ResidentEpisodeIndexUnavailable(RuntimeError):
    """The resident vector index is not loaded.

    Raised rather than returning no results, because an empty list is
    indistinguishable from an honest miss and that ambiguity is what let the
    dense lane stay dead without anyone noticing.
    """


class _EmbeddingSpaceMismatch(RuntimeError):
    """The caller requested vectors from a space this daemon does not own."""


class _EmbeddingCoverageIncomplete(RuntimeError):
    """The active corpus has not been completely published into one space."""


@dataclass(slots=True)
class _ReadWorker:
    connection: sqlite3.Connection
    store: SearchStore
    executor: ThreadPoolExecutor


# FTS segment merging (store._FTS_TABLES). On a copy of david010's index, a
# 64-page slice is well under a second; a merge of the 3.6 GB events index was
# about 3,400 slices of 100 pages and 150 s of work. Live, with publications
# landing between slices, the first 20,000-slice run on david010 finished about
# 40% of it, so a run resumes a part-done merge and runs are an hour apart.
# A new merge rewrites the whole index, so it starts only past 16 segments:
# automerge alone held david010 near 9, and the measured gain was from 21.
FTS_MERGE_PAGES = 64
FTS_MERGE_PAUSE_SECONDS = 0.1
FTS_MERGE_MIN_SEGMENTS = 16
# A full merge rewrites every segment, the largest included. On david010
# (2026-12-10) events_fts was one 852k-page segment (3.5 GB) plus 16 segments of
# 3-134 pages: merging all of them rewrote 3.5 GB to absorb ~250 pages, and the
# check ran at every start and hourly (2.8 GB written in the ten minutes after
# a restart). A tiny segment costs a search about one page read, so a full
# merge waits until the rest adds up to this share of the largest segment;
# until then only same-level merges run (positive page counts), which rewrite
# just the small segments. Each byte of the big segment is then rewritten
# about once per 25% of index growth instead of every hour.
FTS_FULL_MERGE_MIN_FRACTION = 0.25


def fts_full_merge_due(structure: dict[str, Any]) -> bool:
    """True when the segments other than the largest hold enough pages to justify rewriting it."""

    largest = int(structure.get("largest_leaf_pages") or 0)
    rest = int(structure.get("leaf_pages") or 0) - largest
    return rest >= FTS_FULL_MERGE_MIN_FRACTION * largest


FTS_MERGE_INTERVAL_SECONDS = 3_600.0
FTS_MERGE_RETRY_SECONDS = 300.0
FTS_MERGE_MAX_SLICES = 20_000


class SearchDaemon:
    def __init__(self, *, database_path: Path, socket_path: Path) -> None:
        self._e2e_reset_enabled = os.getenv("ENVIRONMENT", "").strip() == "test:e2e" and os.getenv("TESTING", "").strip().lower() in {
            "1",
            "true",
            "yes",
            "on",
        }
        self.database_path = database_path.expanduser().resolve()
        self.socket_path = socket_path.expanduser().resolve()
        self.lock_path = self.database_path.with_suffix(f"{self.database_path.suffix}.searchd.lock")
        self._lock_handle = None
        self._connection = None
        self._store: SearchStore | None = None
        self._store_identity: dict[str, str] | None = None
        self._dense_index: ResidentEpisodeIndex | None = None
        self._dense_refresh_task: asyncio.Task[None] | None = None
        self._fts_merge_task: asyncio.Task[None] | None = None
        self._io_summary_task: asyncio.Task[None] | None = None
        self._dense_refresh_generation = 0
        self._dense_refreshed_generation = 0
        self._dense_refresh_waiters: list[tuple[int, str | None, asyncio.Future[None]]] = []
        self._dense_known_unservable = False
        self._closing = False
        self._executor: ThreadPoolExecutor | None = None
        self._read_workers: asyncio.Queue[_ReadWorker] | None = None
        self._all_read_workers: list[_ReadWorker] = []
        self._worklog_worker: _ReadWorker | None = None
        self._worklog_lock = asyncio.Lock()
        self._embedding_source_worker: _ReadWorker | None = None
        self._embedding_source_lock = asyncio.Lock()
        self._server: asyncio.AbstractServer | None = None
        self._idle_connections: set[asyncio.StreamWriter] = set()
        self._closing_connections = False
        self._published_inode: tuple[int, int] | None = None

    @property
    def _read_connection(self) -> sqlite3.Connection | None:
        """Compatibility access for focused tests; production uses the worker queue."""

        return self._all_read_workers[0].connection if self._all_read_workers else None

    @property
    def _read_store(self) -> SearchStore | None:
        """Compatibility access for focused tests; production uses the worker queue."""

        return self._all_read_workers[0].store if self._all_read_workers else None

    async def start(self) -> None:
        self._closing = False
        self.database_path.parent.mkdir(parents=True, exist_ok=True)
        self.socket_path.parent.mkdir(mode=0o700, parents=True, exist_ok=True)
        parent = self.socket_path.parent.lstat()
        if stat.S_ISLNK(parent.st_mode) or not stat.S_ISDIR(parent.st_mode) or parent.st_uid != os.getuid():
            raise RuntimeError("searchd socket parent is unsafe")
        os.chmod(self.socket_path.parent, 0o700)
        await self._acquire_lock()
        startup_io = io_meter.thread_io()
        try:
            self._connection = open_search_database(self.database_path)
            self._store = SearchStore(self._connection)
            self._store.startup_maintenance()
            ping = self._store.ping()
            self._store_identity = {
                "store_id": str(ping["store_id"]),
                "schema_generation": str(ping["schema_generation"]),
            }
            pruned = self._store.prune_inactive_embedding_spaces(active_model=ACTIVE_EMBEDDING_MODEL)
            if pruned["vectors"] or pruned["publications"]:
                logger.info("searchd pruned inactive embedding spaces %s", pruned)
            # The resident vectors load after the socket is published (below).
            # Loading them first held lexical search, which never reads them,
            # at 503 for the length of the load on every restart (3 s for 52k
            # vectors, longer on bigger stores). Until the first load lands,
            # `search.embedding.query.v2` answers `dense_index_unavailable`,
            # never an empty success.
            self._dense_index = ResidentEpisodeIndex(model=ACTIVE_EMBEDDING_MODEL, dims=ACTIVE_EMBEDDING_DIMS)
            # The commit -> invalidate -> coalesced refresh ordering below is
            # correct because mutations and snapshot loads share exactly one
            # FIFO executor. Raising this count can publish a snapshot that
            # predates a concurrent committed mutation.
            self._executor = io_meter.MeteredExecutor(max_workers=1, thread_name_prefix="searchd-sqlite")
            worker_count = min(2, max(1, (os.cpu_count() or 1) // 2))
            self._read_workers = asyncio.Queue(maxsize=worker_count)
            for index in range(worker_count):
                worker = self._new_read_worker(f"searchd-read-{index}")
                self._all_read_workers.append(worker)
                self._read_workers.put_nowait(worker)
            self._worklog_worker = self._new_read_worker("searchd-worklog")
            self._embedding_source_worker = self._new_read_worker("searchd-embedding-source")
            self._prepare_socket()
            temporary = self.socket_path.with_name(f".{self.socket_path.name}.tmp.{os.getpid()}")
            if len(os.fsencode(temporary)) >= 104:
                raise RuntimeError("searchd socket path exceeds the portable Unix limit")
            temporary.unlink(missing_ok=True)
            self._server = await asyncio.start_unix_server(self._handle_connection, path=temporary)
            os.chmod(temporary, 0o600)
            os.replace(temporary, self.socket_path)
            published = self.socket_path.stat()
            self._published_inode = (published.st_dev, published.st_ino)
            # The first load is an ordinary full refresh: it runs on the single
            # writer executor, so a mutation committed meanwhile is either
            # read by it or refreshed after it, and a failed load retries.
            self._dense_refresh_generation += 1
            self._dense_refresh_task = asyncio.create_task(self._refresh_dense_snapshots(), name="searchd-dense-refresh")
            self._fts_merge_task = asyncio.create_task(self._merge_fts_postings(), name="searchd-fts-merge")
            io_meter.METER.record("startup", startup_io, io_meter.thread_io())
            self._io_summary_task = asyncio.create_task(self._log_io_summaries(), name="searchd-io-summary")
        except BaseException:
            await self.close()
            raise

    async def serve_forever(self) -> None:
        if self._server is None:
            raise RuntimeError("searchd is not started")
        async with self._server:
            await self._server.serve_forever()

    def drop_idle_connections(self) -> None:
        self._closing_connections = True
        for writer in list(self._idle_connections):
            writer.close()
        self._idle_connections.clear()

    async def close(self) -> None:
        self._closing = True
        self.drop_idle_connections()
        if self._server is not None:
            self._server.close()
            await self._server.wait_closed()
            self._server = None
        self._unlink_socket()
        self._store = None
        self._store_identity = None
        # Every refresh waiter represents a mutation already committed to
        # SQLite. A closing daemon need not rebuild a snapshot it will never
        # serve; acknowledge those commits and let the next start load them.
        for _, _, waiter in self._dense_refresh_waiters:
            if not waiter.done():
                waiter.set_result(None)
        self._dense_refresh_waiters.clear()
        if self._fts_merge_task is not None:
            self._fts_merge_task.cancel()
            await asyncio.gather(self._fts_merge_task, return_exceptions=True)
            self._fts_merge_task = None
        if self._io_summary_task is not None:
            self._io_summary_task.cancel()
            await asyncio.gather(self._io_summary_task, return_exceptions=True)
            self._io_summary_task = None
        io_meter.log_summary()
        if self._dense_refresh_task is not None:
            self._dense_refresh_task.cancel()
            await asyncio.gather(self._dense_refresh_task, return_exceptions=True)
            self._dense_refresh_task = None
        if self._executor is not None:
            self._executor.shutdown(wait=True, cancel_futures=True)
            self._executor = None
        for worker in self._all_read_workers:
            worker.executor.shutdown(wait=True, cancel_futures=True)
            worker.connection.close()
        self._all_read_workers.clear()
        self._read_workers = None
        if self._worklog_worker is not None:
            self._worklog_worker.executor.shutdown(wait=True, cancel_futures=True)
            self._worklog_worker.connection.close()
            self._worklog_worker = None
        if self._embedding_source_worker is not None:
            self._embedding_source_worker.executor.shutdown(wait=True, cancel_futures=True)
            self._embedding_source_worker.connection.close()
            self._embedding_source_worker = None
        if self._connection is not None:
            self._connection.close()
            self._connection = None
        if self._lock_handle is not None:
            fcntl.flock(self._lock_handle.fileno(), fcntl.LOCK_UN)
            self._lock_handle.close()
            self._lock_handle = None

    async def _acquire_lock(self) -> None:
        handle = self.lock_path.open("a+", encoding="utf-8")
        started = time.monotonic()
        try:
            while True:
                try:
                    fcntl.flock(handle.fileno(), fcntl.LOCK_EX | fcntl.LOCK_NB)
                    break
                except BlockingIOError as exc:
                    if time.monotonic() - started >= OWNER_RELEASE_WAIT_SECONDS:
                        raise RuntimeError("searchd database is already owned") from exc
                    await asyncio.sleep(_OWNER_RELEASE_POLL_SECONDS)
        except BaseException:
            handle.close()
            raise
        waited_ms = (time.monotonic() - started) * 1000
        if waited_ms >= _OWNER_RELEASE_POLL_SECONDS * 1000:
            logger.info("searchd took over the database after its previous owner exited waited_ms=%.0f", waited_ms)
        self._lock_handle = handle

    def _prepare_socket(self) -> None:
        try:
            entry = self.socket_path.lstat()
        except FileNotFoundError:
            return
        if stat.S_ISLNK(entry.st_mode) or not stat.S_ISSOCK(entry.st_mode) or entry.st_uid != os.getuid():
            raise RuntimeError("searchd socket path is unsafe")
        self.socket_path.unlink()

    def _unlink_socket(self) -> None:
        if self._published_inode is None:
            return
        try:
            current = self.socket_path.stat()
        except FileNotFoundError:
            self._published_inode = None
            return
        if (current.st_dev, current.st_ino) == self._published_inode and stat.S_ISSOCK(current.st_mode):
            self.socket_path.unlink()
        self._published_inode = None

    async def _handle_connection(self, reader: asyncio.StreamReader, writer: asyncio.StreamWriter) -> None:
        try:
            while not self._closing_connections:
                self._idle_connections.add(writer)
                try:
                    request = await read_frame(reader)
                finally:
                    self._idle_connections.discard(writer)
                if not isinstance(request, CatalogRpcRequest):
                    raise ProtocolError("invalid_request", "searchd accepts request frames only")
                response = await self._dispatch(request)
                await write_frame(writer, response)
        except (EOFError, asyncio.IncompleteReadError, ConnectionError, ProtocolError):
            pass
        finally:
            self._idle_connections.discard(writer)
            writer.close()
            try:
                await writer.wait_closed()
            except OSError:
                pass

    async def _dispatch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        io_meter.current_label.set(request.method)
        subject = request.params.get("session_id") if isinstance(request.params, dict) else None
        io_meter.current_subject.set(subject if isinstance(subject, str) else None)
        if time.monotonic_ns() > int(request.deadline_mono_ns):
            return self._error(request, "deadline_exceeded", "request deadline exceeded", retryable=True)
        if (
            self._store is None
            or self._executor is None
            or self._read_workers is None
            or self._worklog_worker is None
            or self._embedding_source_worker is None
        ):
            return self._error(request, "catalog_unavailable", "search index is not ready", retryable=True)
        try:
            if request.method == "test.user_data.reset.v2" and self._e2e_reset_enabled:
                if request.params:
                    return self._error(request, "invalid_request", "test.user_data.reset.v2 accepts no parameters")
                return self._result(
                    request,
                    await self._run_with_dense_refresh(self._store.reset_e2e_user_data),
                )
            if request.method == "search.ping.v2":
                ping = await self._run_interactive_read(
                    lambda store: store.ping(),
                    deadline_mono_ns=int(request.deadline_mono_ns),
                )
                coverage = (
                    self._dense_index.coverage.as_dict() if self._dense_index is not None else {"integrity_ready": False, "complete": False}
                )
                return self._result(
                    request,
                    {
                        **ping,
                        "pid": os.getpid(),
                        "embedding_coverage": coverage,
                        "dense_index_ready": self._dense_index is not None and self._dense_index.ready,
                    },
                )
            if request.method == "search.index.object.v2":
                params = _index_object_params(request.params)
                return self._result(request, await self._run(self._store.index_object, **params))
            if request.method == "search.index.objects.v2":
                params = _index_objects_params(request.params)
                return self._result(request, await self._run(self._store.index_objects, **params))
            if request.method == "search.index.objects.reuse.v2":
                params = _reuse_objects_params(request.params)
                return self._result(request, await self._run(self._store.reuse_indexed_objects, **params))
            if request.method == "search.index.publish.v2":
                params = _publish_params(request.params)
                # A metadata-only publication can change dense scope without
                # changing vectors. Refresh that session's resident metadata;
                # ordinary publication waits for its embedding write.
                published = await self._run_with_dense_refresh(
                    self._store.publish_generation,
                    refresh=lambda result: bool(result.get("device_identity_changed")),
                    **params,
                )
                return self._result(request, published)
            if request.method == "search.embedding.write.v2":
                params = _embedding_write_params(request.params)
                return self._result(
                    request,
                    await self._run_with_dense_refresh(
                        self._store.write_episode_embeddings,
                        refresh=bool(params["complete"]),
                        **params,
                    ),
                )
            if request.method == "search.embedding.hashes.v2":
                params = _embedding_hashes_params(request.params)
                return self._result(
                    request,
                    await self._run_interactive_read(
                        lambda store: store.read_episode_embedding_hashes(**params),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "search.embedding.source.v2":
                params = _embedding_source_params(request.params)
                return self._result(
                    request,
                    await self._run_embedding_source_read(
                        lambda store: store.read_embedding_source(**params),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "search.embedding.query.v2":
                params = _embedding_query_params(request.params)
                # Served from the resident matrix, not by rebuilding 85MB of
                # vectors out of SQLite blobs on every request. An unloaded
                # index is an error, never an empty result: the two are
                # indistinguishable to a caller and that is how a dead lane
                # stayed dead.
                if self._dense_index is None or not self._dense_index.ready:
                    raise _ResidentEpisodeIndexUnavailable
                if params["model"] != self._dense_index.model or params["dims"] != self._dense_index.dims:
                    raise _EmbeddingSpaceMismatch
                # Integrity gates serving; completeness does not. A session that
                # has not finished projecting yet makes the corpus less fresh,
                # which the coverage payload reports to the caller. A corrupt or
                # unlocatable vector makes it wrong, and still fails closed.
                if not self._dense_index.coverage.integrity_ready:
                    raise _EmbeddingCoverageIncomplete
                query = np.frombuffer(params.pop("query_embedding"), dtype="float32")
                params.pop("model", None)
                params.pop("dims", None)
                return self._result(
                    request,
                    {
                        "results": self._dense_index.search(query, require_integrity=True, **params),
                        "coverage": self._dense_index.coverage.as_dict(),
                        **(self._store_identity or {}),
                    },
                )
            if request.method == "search.coverage.v2":
                owner_id = request.params.get("owner_id")
                if not isinstance(owner_id, str) or not owner_id:
                    return self._error(request, "invalid_request", "search.coverage.v2 requires owner_id")
                return self._result(
                    request,
                    await self._run_interactive_read(
                        lambda store: store.search_coverage(owner_id=owner_id),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "search.query.v2":
                params = _search_params(request.params)
                result = await self._run_interactive_read(
                    lambda store: store.search(**params, deadline_ns=int(request.deadline_mono_ns)),
                    deadline_mono_ns=int(request.deadline_mono_ns),
                )
                timing = result.get("timing") if isinstance(result.get("timing"), dict) else {}
                logger.debug(
                    "searchd query scope=%s ranking=%s examined=%s walk_stop=%s query_tokens=%s compiled_tokens=%s results=%s "
                    "admit_ms=%s sql_ms=%s",
                    result.get("search_scope"),
                    result.get("ranking_scope"),
                    result.get("candidates_examined"),
                    result.get("walk_stop"),
                    result.get("query_token_count"),
                    result.get("compiled_token_count"),
                    len(result.get("results") or []),
                    timing.get("admit_ms"),
                    timing.get("sql_ms"),
                )
                return self._result(request, result)
            if request.method == "search.context.v2":
                params = _context_params(request.params)
                return self._result(
                    request,
                    await self._run_interactive_read(
                        lambda store: store.recall_context(**params),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "worklog.day.v2":
                params = _worklog_params(request.params)
                return self._result(
                    request,
                    await self._run_worklog_read(
                        lambda store: store.worklog_day(**params),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "worklog.snapshot.release.v2":
                _exact_keys(request.params, {"snapshot_id", "owner_id"})
                return self._result(
                    request,
                    await self._run_worklog_read(
                        lambda store: store.release_worklog_snapshot(
                            snapshot_id=_uuid(request.params["snapshot_id"], "snapshot_id"),
                            owner_id=_text(request.params["owner_id"], "owner_id", 64),
                        ),
                        deadline_mono_ns=int(request.deadline_mono_ns),
                    ),
                )
            if request.method == "search.session.reclassify_origin.v2":
                params = {"source_commit_seq": 0, **request.params}
                _exact_keys(params, {"session_id", "origin_kind", "observed_at", "source_commit_seq"})
                if params["origin_kind"] not in ("hatch_automation", "test_or_canary"):
                    raise ValueError("origin_kind must be hatch_automation or test_or_canary")
                if params["observed_at"] is not None and not isinstance(params["observed_at"], str):
                    raise ValueError("observed_at must be a string or null")
                if type(params["source_commit_seq"]) is not int or params["source_commit_seq"] < 0:
                    raise ValueError("source_commit_seq is invalid")
                return self._result(
                    request,
                    await self._run_with_dense_refresh(
                        self._store.reclassify_session_origin,
                        session_id=_uuid(params["session_id"], "session_id"),
                        origin_kind=params["origin_kind"],
                        observed_at=params["observed_at"],
                        source_commit_seq=params["source_commit_seq"],
                    ),
                )
            if request.method == "search.session.reconcile_visibility.v2":
                params = {"test_scope_visible": False, **request.params}
                _exact_keys(
                    params,
                    {
                        "session_id",
                        "system_hidden",
                        "test_scope_visible",
                        "user_hidden_from_timeline",
                        "source_commit_seq",
                    },
                )
                if type(params["system_hidden"]) is not bool or type(params["test_scope_visible"]) is not bool:
                    raise ValueError("system_hidden must be a boolean")
                if type(params["user_hidden_from_timeline"]) is not bool:
                    raise ValueError("user_hidden_from_timeline must be a boolean")
                if type(params["source_commit_seq"]) is not int or params["source_commit_seq"] < 0:
                    raise ValueError("source_commit_seq is invalid")
                return self._result(
                    request,
                    await self._run_with_dense_refresh(
                        self._store.reconcile_session_visibility,
                        session_id=_uuid(params["session_id"], "session_id"),
                        system_hidden=params["system_hidden"],
                        test_scope_visible=params["test_scope_visible"],
                        user_hidden_from_timeline=params["user_hidden_from_timeline"],
                        source_commit_seq=params["source_commit_seq"],
                    ),
                )
            if request.method == "search.session.delete.v2":
                _exact_keys(request.params, {"session_id"})
                return self._result(
                    request,
                    await self._run_with_dense_refresh(
                        self._store.delete_session,
                        refresh=lambda result: bool(result.get("changed")),
                        session_id=_uuid(request.params["session_id"], "session_id"),
                    ),
                )
            return self._error(request, "unknown_method", "searchd method is unknown")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        except WorklogPageTooLarge as exc:
            return self._error(request, "record_too_large", str(exc))
        except WorklogSnapshotError as exc:
            return self._error(request, exc.code, str(exc), retryable=exc.code in {"snapshot_capacity", "stale_snapshot"})
        except _ReadDeadlineExceeded:
            return self._error(request, "deadline_exceeded", "search read deadline exceeded", retryable=True)
        except _ResidentEpisodeIndexUnavailable:
            return self._error(request, "dense_index_unavailable", "the resident vector index is not loaded")
        except _EmbeddingSpaceMismatch:
            return self._error(
                request,
                "embedding_space_mismatch",
                "the requested embedding model or dimensions do not match the resident index",
            )
        except _EmbeddingCoverageIncomplete:
            details = self._dense_index.coverage.as_dict() if self._dense_index is not None else None
            return self._error(
                request,
                "embedding_coverage_incomplete",
                "the active embedding corpus is incomplete",
                details=details,
            )
        except ResidentIndexIntegrityError:
            details = self._dense_index.coverage.as_dict() if self._dense_index is not None else None
            return self._error(
                request,
                "embedding_coverage_incomplete",
                "the active embedding corpus is incomplete",
                details=details,
            )
        except Exception:
            # Log the method and traceback. Returning a bare "internal" with no
            # record meant every searchd fault looked identical from the outside
            # and left nothing to diagnose from.
            logger.exception("searchd operation failed method=%s", request.method)
            return self._error(request, "internal", "searchd operation failed")

    async def _log_io_summaries(self) -> None:
        while not self._closing:
            await asyncio.sleep(io_meter.SUMMARY_INTERVAL_SECONDS)
            io_meter.log_summary()

    async def _merge_fts_postings(self) -> None:
        """Keep each FTS index to few segments without rewriting the largest one for nothing.

        Checked at start and then hourly. Past FTS_MERGE_MIN_SEGMENTS it merges
        the small segments among themselves, and everything into one only when
        `fts_full_merge_due`. A merge runs as FTS_MERGE_PAGES-page
        slices with a pause between them, so publications interleave. A run that
        hits the slice cap, fails or is cut off by a restart leaves the merge
        part done in the FTS5 structure, and the next run continues it.
        """

        io_meter.current_label.set("fts_merge")
        while not self._closing and self._store is not None:
            for table in _FTS_TABLES:
                try:
                    structure = await self._run(self._store.fts_structure, table=table)
                    segments = int(structure["segments"])
                    resuming = bool(structure["merging"])
                    if not resuming and segments <= FTS_MERGE_MIN_SEGMENTS:
                        continue
                    largest = int(structure.get("largest_leaf_pages") or 0)
                    # Resuming continues whatever merge is part done; a new one
                    # is a full merge only when the small segments are worth it.
                    full = not resuming and fts_full_merge_due(structure)
                    started = time.monotonic()
                    slices = 0
                    worst = 0.0
                    done = False
                    # Publications landing mid-merge add small segments; the cap
                    # ends a merge that keeps finding new work, and the next run
                    # picks it up.
                    while not done and not self._closing and slices < FTS_MERGE_MAX_SLICES:
                        slice_started = time.monotonic()
                        result = await self._run(self._store.merge_fts_step, table=table, pages=FTS_MERGE_PAGES, start=full and slices == 0)
                        worst = max(worst, time.monotonic() - slice_started)
                        slices += 1
                        done = bool(result["done"])
                        await asyncio.sleep(FTS_MERGE_PAUSE_SECONDS)
                    after = await self._run(self._store.fts_structure, table=table)
                    logger.info(
                        "searchd merged %s full=%s segments=%d->%d leaf_pages=%d largest=%d resumed=%s finished=%s slices=%d seconds=%.0f worst_slice=%.2f",
                        table,
                        full,
                        segments,
                        after["segments"],
                        int(structure.get("leaf_pages") or 0),
                        largest,
                        resuming,
                        done,
                        slices,
                        time.monotonic() - started,
                        worst,
                    )
                except asyncio.CancelledError:
                    raise
                except Exception:
                    logger.exception("searchd FTS merge of %s failed; retrying later", table)
                    await asyncio.sleep(FTS_MERGE_RETRY_SECONDS)
            await asyncio.sleep(FTS_MERGE_INTERVAL_SECONDS)

    async def _run(self, function, **kwargs):
        assert self._executor is not None
        return await asyncio.get_running_loop().run_in_executor(self._executor, lambda: function(**kwargs))

    async def _run_with_dense_refresh(self, function, *, refresh: bool = True, **kwargs):
        """Commit a mutation and preserve a truthful resident coverage gate.

        Rebuilding and revalidating the full matrix after every projector RPC
        makes corpus backfill needlessly rescan blobs it still cannot serve.
        Coverage is invalidated as soon as each commit returns. A live, complete
        corpus awaits its coalesced immutable replacement; an already-incomplete
        corpus defers that rebuild until a relational precheck says full
        validation could open the gate. SQLite remains authoritative if the
        process dies between commit and refresh.
        """

        assert self._executor is not None
        result = await asyncio.get_running_loop().run_in_executor(self._executor, lambda: function(**kwargs))
        should_refresh = refresh(result) if callable(refresh) else refresh
        if self._closing or self._dense_index is None or self._connection is None:
            return result
        store = self._store
        executor = self._executor
        if store is None or executor is None:
            return result
        dense_index = self._dense_index
        if callable(refresh) and not should_refresh and isinstance(result, dict) and result.get("changed") is False:
            # Only explicit durable no-op evidence can preserve fresh coverage.
            # A publication awaiting embeddings still invalidates the snapshot.
            return result
        dense_index.invalidate(allow_stale_reads=not self._dense_known_unservable)
        if not should_refresh:
            mutation_session_id = kwargs.get("session_id")
            if isinstance(mutation_session_id, str):
                await asyncio.get_running_loop().run_in_executor(
                    executor,
                    lambda sid=mutation_session_id: dense_index.sync_session_publication(self._connection, sid),
                )
            # Partial embedding batches are durable but not yet a publishable
            # session snapshot. Keep serving the last truthful resident view
            # and rebuild once, after the final complete batch.
            return result
        refresh_active = self._dense_refresh_task is not None and not self._dense_refresh_task.done()
        if self._dense_known_unservable and not refresh_active:
            # The last full load found non-finite, unnormalized, unlocatable, or
            # non-contiguous vectors, so dense recall is closed until those
            # specific sessions are rewritten. Rebuilding and validating the
            # whole matrix on every unrelated write only burns CPU and stalls
            # interactive lexical reads while the gate stays shut, so rebuild
            # only when a mutation touches a session that is actually blocking.
            #
            # This used to also run a relational completeness precheck, because
            # an incomplete corpus could not serve either. Incompleteness is now
            # served and reported rather than gated, so completeness no longer
            # tells us anything about whether a rebuild is worthwhile here.
            blocking_session_ids = dense_index.nonrelational_blocking_session_ids
            mutation_session_id = kwargs.get("session_id")
            if blocking_session_ids and isinstance(mutation_session_id, str) and mutation_session_id not in blocking_session_ids:
                return result
            if self._closing:
                return result
        self._dense_refresh_generation += 1
        generation = self._dense_refresh_generation
        waiter = asyncio.get_running_loop().create_future()
        self._dense_refresh_waiters.append(
            (generation, kwargs.get("session_id") if isinstance(kwargs.get("session_id"), str) else None, waiter)
        )
        if self._dense_refresh_task is None or self._dense_refresh_task.done():
            self._dense_refresh_task = asyncio.create_task(self._refresh_dense_snapshots(), name="searchd-dense-refresh")
        await waiter
        return result

    async def _refresh_dense_snapshots(self) -> None:
        assert self._executor is not None
        io_meter.current_label.set("dense_refresh")
        try:
            while self._dense_refreshed_generation < self._dense_refresh_generation:
                await asyncio.sleep(_DENSE_REFRESH_COALESCE_SECONDS)
                target_generation = self._dense_refresh_generation
                assert self._dense_index is not None and self._connection is not None
                retry_seconds = 0.05
                full_reload_required = False
                while True:
                    try:
                        batch_waiters = [
                            session_id for generation, session_id, _ in self._dense_refresh_waiters if generation <= target_generation
                        ]
                        sessions = {session_id for session_id in batch_waiters if session_id is not None}
                        # A prior integrity failure has no trustworthy counters
                        # to carry forward; recovery must validate the complete
                        # SQLite state before reopening the dense gate.
                        if sessions and None not in batch_waiters and not self._dense_known_unservable and not full_reload_required:
                            for session_id in sessions:
                                await asyncio.get_running_loop().run_in_executor(
                                    self._executor,
                                    lambda session_id=session_id: self._dense_index.refresh_session(self._connection, session_id),
                                )
                        else:
                            first_load = not self._dense_index.ready
                            load_started = time.monotonic()
                            await asyncio.get_running_loop().run_in_executor(
                                self._executor,
                                lambda: self._dense_index.load(self._connection),
                            )
                            if first_load:
                                logger.info(
                                    "searchd resident index loaded vectors=%d elapsed_ms=%.0f",
                                    self._dense_index.size,
                                    (time.monotonic() - load_started) * 1000,
                                )
                        self._dense_known_unservable = not self._dense_index.coverage.integrity_ready
                        break
                    except asyncio.CancelledError:
                        raise
                    except Exception:
                        # The committed SQLite state is still authoritative and
                        # coverage remains closed. Retry here so one transient
                        # read/allocation failure cannot disable dense recall
                        # until an unrelated future mutation happens to arrive.
                        logger.exception("searchd dense snapshot refresh failed; retrying")
                        # A session apply can have changed a mutable slab before
                        # failing. Rebuild from SQLite rather than retrying a
                        # partial delta against unknown in-memory state.
                        full_reload_required = True
                        await asyncio.sleep(retry_seconds)
                        retry_seconds = min(1.0, retry_seconds * 2)
                self._dense_refreshed_generation = target_generation
                remaining: list[tuple[int, str | None, asyncio.Future[None]]] = []
                for generation, session_id, waiter in self._dense_refresh_waiters:
                    if generation <= target_generation:
                        if not waiter.done():
                            waiter.set_result(None)
                    else:
                        remaining.append((generation, session_id, waiter))
                self._dense_refresh_waiters = remaining
        except BaseException as exc:
            for _, _, waiter in self._dense_refresh_waiters:
                if not waiter.done():
                    if isinstance(exc, asyncio.CancelledError):
                        waiter.cancel()
                    else:
                        waiter.set_exception(exc)
            self._dense_refresh_waiters.clear()
            raise
        finally:
            self._dense_refresh_task = None

    def _new_read_worker(self, name: str) -> _ReadWorker:
        connection = open_search_read_database(self.database_path)
        return _ReadWorker(
            connection=connection,
            store=SearchStore(connection),
            executor=io_meter.MeteredExecutor(max_workers=1, thread_name_prefix=name),
        )

    async def _run_interactive_read(self, function, *, deadline_mono_ns: int) -> dict[str, object]:
        assert self._read_workers is not None
        deadline = deadline_mono_ns / 1_000_000_000
        queued_at = time.monotonic()
        try:
            async with asyncio.timeout_at(deadline):
                worker = await self._read_workers.get()
        except TimeoutError as exc:
            raise _ReadDeadlineExceeded from exc
        admitted_at = time.monotonic()
        execution = asyncio.get_running_loop().run_in_executor(
            worker.executor,
            lambda: self._execute_read(worker.connection, lambda: function(worker.store), deadline_mono_ns),
        )
        try:
            async with asyncio.timeout_at(deadline):
                result = await asyncio.shield(execution)
            completed_at = time.monotonic()
            payload = dict(result)
            payload["timing"] = {
                "admit_ms": round((admitted_at - queued_at) * 1000, 1),
                "sql_ms": round((completed_at - admitted_at) * 1000, 1),
                "active_readers": len(self._all_read_workers) - self._read_workers.qsize(),
                "queued_readers": self._read_workers.qsize(),
            }
            return payload
        except TimeoutError as exc:
            # Capture this worker now. The local variable is cleared below so
            # the finally block does not return it before its SQLite call has
            # unwound; a closure over the variable itself would later see None
            # and permanently reduce the read pool after a deadline.
            execution.add_done_callback(lambda completed, finished_worker=worker: self._return_finished_worker(finished_worker, completed))
            worker = None
            raise _ReadDeadlineExceeded from exc
        finally:
            if worker is not None:
                self._read_workers.put_nowait(worker)

    def _return_finished_worker(self, worker: _ReadWorker, completed: asyncio.Future) -> None:
        """Return a timed-out worker only after its SQLite call has unwound."""

        try:
            completed.result()
        except (Exception, asyncio.CancelledError):
            pass
        if self._read_workers is not None:
            self._read_workers.put_nowait(worker)

    async def _run_worklog_read(self, function, *, deadline_mono_ns: int) -> dict[str, object]:
        assert self._worklog_worker is not None
        deadline = deadline_mono_ns / 1_000_000_000
        try:
            async with asyncio.timeout_at(deadline):
                await self._worklog_lock.acquire()
        except TimeoutError as exc:
            raise _ReadDeadlineExceeded from exc
        worker = self._worklog_worker
        try:
            return await asyncio.get_running_loop().run_in_executor(
                worker.executor,
                lambda: self._execute_read(worker.connection, lambda: function(worker.store), deadline_mono_ns),
            )
        finally:
            self._worklog_lock.release()

    async def _run_embedding_source_read(self, function, *, deadline_mono_ns: int) -> dict[str, object]:
        """Run projector bulk reads outside the latency-sensitive user pool."""

        assert self._embedding_source_worker is not None
        deadline = deadline_mono_ns / 1_000_000_000
        try:
            async with asyncio.timeout_at(deadline):
                await self._embedding_source_lock.acquire()
        except TimeoutError as exc:
            raise _ReadDeadlineExceeded from exc
        worker = self._embedding_source_worker
        try:
            return await asyncio.get_running_loop().run_in_executor(
                worker.executor,
                lambda: self._execute_read(worker.connection, lambda: function(worker.store), deadline_mono_ns),
            )
        finally:
            self._embedding_source_lock.release()

    @staticmethod
    def _execute_read(connection: sqlite3.Connection, function, deadline_mono_ns: int):
        if time.monotonic_ns() >= deadline_mono_ns:
            raise _ReadDeadlineExceeded
        interrupted = False
        connection.set_progress_handler(
            lambda: int(time.monotonic_ns() >= deadline_mono_ns),
            10_000,
        )
        try:
            return function()
        except sqlite3.OperationalError as exc:
            if str(exc) == "interrupted":
                interrupted = True
                raise _ReadDeadlineExceeded from exc
            raise
        finally:
            connection.set_progress_handler(None, 0)
            if interrupted and connection.in_transaction:
                connection.rollback()

    @staticmethod
    def _result(request: CatalogRpcRequest, result: dict[str, object]) -> CatalogRpcResponse:
        return CatalogRpcResponse(id=request.id, result=result)

    @staticmethod
    def _error(
        request: CatalogRpcRequest,
        code: str,
        message: str,
        *,
        retryable: bool = False,
        details: dict[str, object] | None = None,
    ) -> CatalogRpcResponse:
        return CatalogRpcResponse(
            id=request.id,
            error=CatalogRpcError(
                code=code,
                message=message,
                retryable=retryable,
                retry_after_ms=None,
                details=details or {},
            ),
        )


def _exact_keys(value: dict, expected: set[str]) -> None:
    if set(value) != expected:
        raise ValueError("request fields do not match the searchd contract")


def _text(value: object, field: str, maximum: int, *, optional: bool = False) -> str | None:
    if value is None and optional:
        return None
    if not isinstance(value, str) or not value or len(value.encode()) > maximum:
        raise ValueError(f"{field} must be a bounded non-empty string")
    return value


def _uuid(value: object, field: str) -> str:
    try:
        parsed = UUID(str(value))
    except ValueError as exc:
        raise ValueError(f"{field} must be a UUID") from exc
    if str(parsed) != value:
        raise ValueError(f"{field} must be a canonical UUID")
    return str(parsed)


def _revision(value: object, field: str) -> int:
    if not isinstance(value, str) or not value.isdecimal() or int(value) >= 1 << 63:
        raise ValueError(f"{field} must be a decimal i63 string")
    return int(value)


# Matches the projector's reuse batch (search_v2_projector.REUSE_BATCH_SIZE):
# one call is one write transaction, so it stays short.
REUSE_OBJECT_IDS_LIMIT = 2_000


def _reuse_objects_params(value: dict) -> dict:
    _exact_keys(value, {"session_id", "generation_id", "desired_revision", "object_ids", "after_object_id", "through_end"})
    object_ids = value["object_ids"]
    if not isinstance(object_ids, list) or len(object_ids) > REUSE_OBJECT_IDS_LIMIT:
        raise ValueError("object_ids must be a bounded list")
    for object_id in object_ids:
        if not isinstance(object_id, str) or _HASH.fullmatch(object_id) is None:
            raise ValueError("object_ids must be lowercase SHA-256 hashes")
    after_object_id = value["after_object_id"]
    if after_object_id is not None and (not isinstance(after_object_id, str) or _HASH.fullmatch(after_object_id) is None):
        raise ValueError("after_object_id must be null or a lowercase SHA-256 hash")
    if not isinstance(value["through_end"], bool):
        raise ValueError("through_end must be a boolean")
    return {
        "session_id": _uuid(value["session_id"], "session_id"),
        "generation_id": _uuid(value["generation_id"], "generation_id"),
        "desired_revision": _revision(value["desired_revision"], "desired_revision"),
        "object_ids": object_ids,
        "after_object_id": after_object_id,
        "through_end": value["through_end"],
    }


INDEX_OBJECTS_MAX_BATCH = 200


def _index_objects_params(value: dict) -> dict:
    _exact_keys(value, {"objects"})
    objects = value["objects"]
    if not isinstance(objects, list) or not 1 <= len(objects) <= INDEX_OBJECTS_MAX_BATCH:
        raise ValueError(f"objects must be a list of 1 to {INDEX_OBJECTS_MAX_BATCH} render objects")
    parsed = []
    for item in objects:
        if not isinstance(item, dict):
            raise ValueError("each object must be an object")
        parsed.append(_index_object_params(item))
    return {"objects": parsed}


def _index_object_params(value: dict) -> dict:
    expected = {
        "session_id",
        "generation_id",
        "object_id",
        "desired_revision",
        "provider",
        "machine_id",
        "project",
        "environment",
        "cwd",
        "git_repo",
        "opaque_source_id",
        "source_epoch",
        "records",
    }
    _exact_keys(value, expected)
    object_id = value["object_id"]
    if not isinstance(object_id, str) or _HASH.fullmatch(object_id) is None:
        raise ValueError("object_id must be a lowercase SHA-256 hash")
    provider = _text(value["provider"], "provider", 32)
    if _PROVIDER.fullmatch(provider) is None:
        raise ValueError("provider is not canonical")
    records = value["records"]
    if not isinstance(records, list) or len(records) > 10_000:
        raise ValueError("records must be a bounded list")
    parsed_records = []
    required_record_fields = {
        "event_id",
        "record_ordinal",
        "order_time_us",
        "source_position",
        "event_subordinal",
        "role",
        "interaction_kind",
        "content_text",
        "tool_name",
        "tool_output_text",
        "tool_call_id",
        "thread_id",
        "branch_kind",
    }
    optional_record_fields = {"tool_input_text"}
    for record in records:
        if (
            not isinstance(record, dict)
            or not required_record_fields.issubset(record)
            or not set(record).issubset(required_record_fields | optional_record_fields)
        ):
            raise ValueError("search record fields are invalid")
        record.setdefault("tool_input_text", None)
        if (
            not isinstance(record["event_id"], str)
            or not 0 < len(record["event_id"].encode()) <= 255
            or type(record["record_ordinal"]) is not int
            or not 0 <= record["record_ordinal"] < 10_000
            or type(record["order_time_us"]) is not int
            or not -(1 << 63) <= record["order_time_us"] < 1 << 63
            or type(record["source_position"]) is not int
            # Stored as a signed 64-bit integer, so it sorts as one.
            or not 0 <= record["source_position"] < 1 << 63
            or type(record["event_subordinal"]) is not int
            or not 0 <= record["event_subordinal"] < 1 << 32
            or record["role"] not in _ROLES
            or (record["interaction_kind"] is not None and not isinstance(record["interaction_kind"], str))
        ):
            raise ValueError("search record identity is invalid")
        for field, maximum in (
            ("content_text", 2_097_152),
            ("tool_name", 255),
            ("tool_input_text", 65_536),
            ("tool_output_text", 2_097_152),
            ("tool_call_id", 255),
            ("thread_id", 255),
            ("branch_kind", 64),
            ("interaction_kind", 64),
        ):
            item = record[field]
            if item is not None and (not isinstance(item, str) or len(item.encode()) > maximum):
                raise ValueError(f"search record {field} is invalid")
        parsed_records.append(dict(record))
    return {
        "session_id": _uuid(value["session_id"], "session_id"),
        "generation_id": _uuid(value["generation_id"], "generation_id"),
        "object_id": object_id,
        "desired_revision": _revision(value["desired_revision"], "desired_revision"),
        "provider": provider,
        "machine_id": _text(value["machine_id"], "machine_id", 255),
        "project": _text(value["project"], "project", 255, optional=True),
        "environment": _text(value["environment"], "environment", 32),
        "cwd": _text(value["cwd"], "cwd", 4_096, optional=True),
        "git_repo": _text(value["git_repo"], "git_repo", 500, optional=True),
        "opaque_source_id": _text(value["opaque_source_id"], "opaque_source_id", 4_096),
        "source_epoch": _uuid(value["source_epoch"], "source_epoch"),
        "records": parsed_records,
    }


def _publish_params(value: dict) -> dict:
    required = {
        "session_id",
        "generation_id",
        "owner_id",
        "desired_revision",
        "object_count",
        "object_set_hash",
        "event_count",
        "project",
        "provider",
        "environment",
        "cwd",
        "git_repo",
        "started_at",
        "hidden_from_default_timeline",
        "origin_kind",
    }
    optional = {"device_id", "test_scope_visible", "user_hidden_from_timeline", "source_commit_seq", "tombstoned"}
    if not required.issubset(value) or not set(value).issubset(required | optional):
        raise ValueError("request fields do not match the searchd contract")
    value = {
        "device_id": None,
        "test_scope_visible": False,
        "user_hidden_from_timeline": False,
        "source_commit_seq": 0,
        "tombstoned": False,
        **value,
    }
    for field in ("object_count", "event_count"):
        if type(value[field]) is not int or not 0 <= value[field] <= 1_000_000_000:
            raise ValueError(f"{field} is invalid")
    if type(value["hidden_from_default_timeline"]) is not bool or type(value["test_scope_visible"]) is not bool:
        raise ValueError("hidden_from_default_timeline must be a boolean")
    if type(value["user_hidden_from_timeline"]) is not bool or type(value["tombstoned"]) is not bool:
        raise ValueError("search visibility booleans are invalid")
    if type(value["source_commit_seq"]) is not int or value["source_commit_seq"] < 0:
        raise ValueError("source_commit_seq is invalid")
    object_set_hash = value["object_set_hash"]
    if not isinstance(object_set_hash, str) or _HASH.fullmatch(object_set_hash) is None:
        raise ValueError("object_set_hash must be a lowercase SHA-256 hash")
    provider = _text(value["provider"], "provider", 32)
    if _PROVIDER.fullmatch(provider) is None:
        raise ValueError("provider is not canonical")
    return {
        "session_id": _uuid(value["session_id"], "session_id"),
        "generation_id": _uuid(value["generation_id"], "generation_id"),
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "desired_revision": _revision(value["desired_revision"], "desired_revision"),
        "object_count": value["object_count"],
        "object_set_hash": object_set_hash,
        "event_count": value["event_count"],
        "device_id": _text(value["device_id"], "device_id", 255, optional=True),
        "project": _text(value["project"], "project", 255, optional=True),
        "provider": provider,
        "environment": _text(value["environment"], "environment", 32),
        "cwd": _text(value["cwd"], "cwd", 4_096, optional=True),
        "git_repo": _text(value["git_repo"], "git_repo", 500, optional=True),
        "started_at": _text(value["started_at"], "started_at", 64),
        "hidden_from_default_timeline": value["hidden_from_default_timeline"],
        "test_scope_visible": value["test_scope_visible"],
        "origin_kind": _text(value["origin_kind"], "origin_kind", 64, optional=True),
        "user_hidden_from_timeline": value["user_hidden_from_timeline"],
        "source_commit_seq": value["source_commit_seq"],
        "tombstoned": value["tombstoned"],
    }


def _embedding_write_params(value: dict) -> dict:
    _exact_keys(
        value,
        {
            "session_id",
            "owner_id",
            "generation_id",
            "revision",
            "model",
            "dims",
            "complete",
            "desired_episode_ordinals",
            "episodes",
            "reused_episodes",
        },
    )
    dims = value["dims"]
    model = _text(value["model"], "model", 255)
    episodes = value["episodes"]
    desired_episode_ordinals = value["desired_episode_ordinals"]
    reused_episodes = value["reused_episodes"]
    complete = value["complete"]
    if (
        type(dims) is not int
        or not 1 <= dims <= 16_384
        or not isinstance(episodes, list)
        or len(episodes) > 512
        or not isinstance(reused_episodes, list)
        or len(reused_episodes) > 1_000_000
        or type(complete) is not bool
    ):
        raise ValueError("embedding write dimensions or episodes are invalid")
    if model != ACTIVE_EMBEDDING_MODEL or dims != ACTIVE_EMBEDDING_DIMS:
        raise _EmbeddingSpaceMismatch
    if complete != (desired_episode_ordinals is not None):
        raise ValueError("complete embedding writes require the full desired episode set")
    if desired_episode_ordinals is not None:
        if (
            not isinstance(desired_episode_ordinals, list)
            or len(desired_episode_ordinals) > 1_000_000
            or any(type(ordinal) is not int or ordinal < 0 for ordinal in desired_episode_ordinals)
            or len(set(desired_episode_ordinals)) != len(desired_episode_ordinals)
        ):
            raise ValueError("desired embedding episode ordinals are invalid")
    parsed = []
    for episode in episodes:
        if not isinstance(episode, dict) or set(episode) != {
            "episode_ordinal",
            "event_index_start",
            "event_index_end",
            "start_order_time_us",
            "content_hash",
            "embedding",
        }:
            raise ValueError("embedding episode fields are invalid")
        encoded = episode["embedding"]
        if type(episode["episode_ordinal"]) is not int or episode["episode_ordinal"] < 0:
            raise ValueError("embedding episode ordinal is invalid")
        start_order_time_us = episode["start_order_time_us"]
        if type(start_order_time_us) is not int or start_order_time_us < 0:
            raise ValueError("embedding episode start order time is invalid")
        event_index_start = episode["event_index_start"]
        event_index_end = episode["event_index_end"]
        if (
            type(event_index_start) is not int
            or type(event_index_end) is not int
            or event_index_start < 0
            or event_index_end < event_index_start
        ):
            raise ValueError("embedding episode event range is invalid")
        if not isinstance(episode["content_hash"], str) or _HASH.fullmatch(episode["content_hash"]) is None:
            raise ValueError("embedding content hash is invalid")
        if not isinstance(encoded, str):
            raise ValueError("embedding must be base64")
        try:
            embedding = base64.b64decode(encoded, validate=True)
        except ValueError as exc:
            raise ValueError("embedding must be base64") from exc
        if len(embedding) != dims * 4:
            raise ValueError("embedding dimensions do not match payload")
        vector = np.frombuffer(embedding, dtype=np.float32)
        if not np.isfinite(vector).all():
            raise ValueError("embedding must be finite")
        if not np.isclose(float(np.linalg.norm(vector)), 1.0, rtol=1e-4, atol=1e-4):
            raise ValueError("embedding must be L2-normalized")
        parsed.append({**episode, "embedding": embedding})
    parsed_reused = []
    for episode in reused_episodes:
        if not isinstance(episode, dict) or set(episode) != {
            "episode_ordinal",
            "event_index_start",
            "event_index_end",
            "start_order_time_us",
            "content_hash",
        }:
            raise ValueError("reused embedding episode fields are invalid")
        if type(episode["episode_ordinal"]) is not int or episode["episode_ordinal"] < 0:
            raise ValueError("reused embedding episode ordinal is invalid")
        start_order_time_us = episode["start_order_time_us"]
        if type(start_order_time_us) is not int or start_order_time_us < 0:
            raise ValueError("reused embedding episode start order time is invalid")
        event_index_start = episode["event_index_start"]
        event_index_end = episode["event_index_end"]
        if (
            type(event_index_start) is not int
            or type(event_index_end) is not int
            or event_index_start < 0
            or event_index_end < event_index_start
        ):
            raise ValueError("reused embedding episode event range is invalid")
        if not isinstance(episode["content_hash"], str) or _HASH.fullmatch(episode["content_hash"]) is None:
            raise ValueError("reused embedding content hash is invalid")
        parsed_reused.append(dict(episode))
    return {
        "session_id": _uuid(value["session_id"], "session_id"),
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "generation_id": _uuid(value["generation_id"], "generation_id"),
        "revision": _revision(value["revision"], "revision"),
        "model": model,
        "dims": dims,
        "complete": complete,
        "desired_episode_ordinals": desired_episode_ordinals,
        "episodes": parsed,
        "reused_episodes": parsed_reused,
    }


def _embedding_hashes_params(value: dict) -> dict:
    _exact_keys(value, {"session_id", "model", "dims"})
    model = _text(value["model"], "model", 255)
    dims = value["dims"]
    if model != ACTIVE_EMBEDDING_MODEL or dims != ACTIVE_EMBEDDING_DIMS:
        raise _EmbeddingSpaceMismatch
    return {"session_id": _uuid(value["session_id"], "session_id"), "model": model, "dims": dims}


def _embedding_source_params(value: dict) -> dict:
    _exact_keys(value, {"session_id", "expected_generation_id", "expected_revision", "after", "limit"})
    expected_generation_id = value["expected_generation_id"]
    expected_revision = value["expected_revision"]
    after = value["after"]
    limit = value["limit"]
    if expected_generation_id is not None:
        expected_generation_id = _uuid(expected_generation_id, "expected_generation_id")
    if expected_revision is not None:
        expected_revision = _revision(expected_revision, "expected_revision")
    if after is not None:
        if (
            not isinstance(after, list)
            or len(after) != 8
            or type(after[0]) is not int
            or type(after[5]) is not int
            or type(after[6]) is not int
            or type(after[7]) is not int
            or any(not isinstance(after[index], str) or not after[index] for index in range(1, 5))
        ):
            raise ValueError("embedding source cursor is invalid")
        after = tuple(after)
    if type(limit) is not int or not 1 <= limit <= 1_000:
        raise ValueError("embedding source limit is invalid")
    return {
        "session_id": _uuid(value["session_id"], "session_id"),
        "expected_generation_id": expected_generation_id,
        "expected_revision": expected_revision,
        "after": after,
        "limit": limit,
    }


def _embedding_query_params(value: dict) -> dict:
    required = {
        "model",
        "owner_id",
        "dims",
        "query_embedding",
        "limit",
        "project",
        "provider",
        "environment",
        "exclude_environments",
        "since_iso",
    }
    optional = {"device_id", "include_origin_hidden", "include_test"}
    if not required.issubset(value) or not set(value).issubset(required | optional):
        raise ValueError("request fields do not match the searchd contract")
    value = {"device_id": None, "include_origin_hidden": False, "include_test": False, **value}
    dims = value["dims"]
    if type(dims) is not int or not 1 <= dims <= 16_384 or type(value["limit"]) is not int or not 1 <= value["limit"] <= 200:
        raise ValueError("embedding query dimensions or limit are invalid")
    try:
        query_embedding = base64.b64decode(value["query_embedding"], validate=True)
    except (TypeError, ValueError) as exc:
        raise ValueError("query_embedding must be base64") from exc
    if len(query_embedding) != dims * 4:
        raise ValueError("query embedding dimensions do not match payload")
    if not np.isfinite(np.frombuffer(query_embedding, dtype=np.float32)).all():
        raise ValueError("query embedding must be finite")
    if type(value["include_origin_hidden"]) is not bool or type(value["include_test"]) is not bool:
        raise ValueError("include_origin_hidden is invalid")
    exclude_environments = value["exclude_environments"]
    if exclude_environments is not None:
        if not isinstance(exclude_environments, list) or len(exclude_environments) > 16:
            raise ValueError("exclude_environments is invalid")
        exclude_environments = [_text(item, "exclude_environments", 32) for item in exclude_environments]
    return {
        "model": _text(value["model"], "model", 255),
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "device_id": _text(value["device_id"], "device_id", 255, optional=True),
        "dims": dims,
        "query_embedding": query_embedding,
        "limit": value["limit"],
        "project": _text(value["project"], "project", 255, optional=True),
        "provider": _text(value["provider"], "provider", 32, optional=True),
        "environment": _text(value["environment"], "environment", 32, optional=True),
        "exclude_environments": exclude_environments,
        "since_iso": _text(value["since_iso"], "since_iso", 64, optional=True),
        "include_origin_hidden": value["include_origin_hidden"],
        "include_test": value["include_test"],
    }


def _search_params(value: dict) -> dict:
    value = {"device_id": None, "include_test": False, **value}
    _exact_keys(
        value,
        {
            "owner_id",
            "device_id",
            "query",
            "project",
            "provider",
            "environment",
            "window_start_us",
            "window_end_us",
            "limit",
            "include_snippets",
            "include_origin_hidden",
            "include_test",
        },
    )
    if type(value["limit"]) is not int or not 1 <= value["limit"] <= 200:
        raise ValueError("limit is invalid")
    if type(value["include_snippets"]) is not bool:
        raise ValueError("include_snippets is invalid")
    if type(value["include_origin_hidden"]) is not bool or type(value["include_test"]) is not bool:
        raise ValueError("include_origin_hidden is invalid")
    for field in ("window_start_us", "window_end_us"):
        item = value[field]
        if item is not None and (type(item) is not int or not -(1 << 63) <= item < 1 << 63):
            raise ValueError(f"{field} is invalid")
    if value["window_start_us"] is not None and value["window_end_us"] is not None:
        if value["window_start_us"] >= value["window_end_us"]:
            raise ValueError("search time window is empty")
    provider = _text(value["provider"], "provider", 32, optional=True)
    if provider is not None and _PROVIDER.fullmatch(provider) is None:
        raise ValueError("provider is not canonical")
    return {
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "device_id": _text(value["device_id"], "device_id", 255, optional=True),
        "query": _text(value["query"], "query", 1_000),
        "project": _text(value["project"], "project", 255, optional=True),
        "provider": provider,
        "environment": _text(value["environment"], "environment", 32, optional=True),
        "window_start_us": value["window_start_us"],
        "window_end_us": value["window_end_us"],
        "limit": value["limit"],
        "include_snippets": value["include_snippets"],
        "include_origin_hidden": value["include_origin_hidden"],
        "include_test": value["include_test"],
    }


def _context_params(value: dict) -> dict:
    _exact_keys(
        value,
        {
            "owner_id",
            "session_id",
            "generation_id",
            "search_event_id",
            "start_order_time_us",
            "before_turns",
            "after_turns",
            "max_content_bytes",
        },
    )
    search_event_id = value["search_event_id"]
    start_order_time_us = value["start_order_time_us"]
    if search_event_id is not None and (type(search_event_id) is not int or search_event_id <= 0):
        raise ValueError("search_event_id is invalid")
    if start_order_time_us is not None and (type(start_order_time_us) is not int or start_order_time_us < 0):
        raise ValueError("start_order_time_us is invalid")
    # One locator or the other. Accepting neither would ask the store to guess
    # which event the caller meant; accepting both would let two disagreeing
    # locators resolve to whichever the store happened to check first.
    if (search_event_id is None) == (start_order_time_us is None):
        raise ValueError("exactly one of search_event_id or start_order_time_us is required")
    if type(value["before_turns"]) is not int or not 0 <= value["before_turns"] <= 5:
        raise ValueError("before_turns is invalid")
    if type(value["after_turns"]) is not int or not 0 <= value["after_turns"] <= 5:
        raise ValueError("after_turns is invalid")
    if type(value["max_content_bytes"]) is not int or not 1 <= value["max_content_bytes"] <= 4_000:
        raise ValueError("max_content_bytes is invalid")
    return {
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "session_id": _uuid(value["session_id"], "session_id"),
        "generation_id": _uuid(value["generation_id"], "generation_id"),
        "search_event_id": search_event_id,
        "start_order_time_us": start_order_time_us,
        "before_turns": value["before_turns"],
        "after_turns": value["after_turns"],
        "max_content_bytes": value["max_content_bytes"],
    }


def _worklog_params(value: dict) -> dict:
    _exact_keys(
        value,
        {
            "owner_id",
            "window_start_us",
            "window_end_us",
            "include_test",
            "section",
            "snapshot_id",
            "offset",
            "limit",
        },
    )
    if (
        type(value["window_start_us"]) is not int
        or type(value["window_end_us"]) is not int
        or value["window_start_us"] >= value["window_end_us"]
        or type(value["include_test"]) is not bool
        or type(value["limit"]) is not int
        or not 1 <= value["limit"] <= 500
        or value["section"] not in {"sessions", "events"}
        or type(value["offset"]) is not int
        or not 0 <= value["offset"] <= 100_000
    ):
        raise ValueError("worklog window is invalid")
    snapshot_value = value["snapshot_id"]
    snapshot_id = _uuid(snapshot_value, "snapshot_id") if snapshot_value is not None else None
    return {
        "owner_id": _text(value["owner_id"], "owner_id", 64),
        "window_start_us": value["window_start_us"],
        "window_end_us": value["window_end_us"],
        "include_test": value["include_test"],
        "section": value["section"],
        "snapshot_id": snapshot_id,
        "offset": value["offset"],
        "limit": value["limit"],
    }


__all__ = ["SearchDaemon"]
