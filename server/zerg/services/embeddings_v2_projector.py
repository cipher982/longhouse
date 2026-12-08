"""Episode embedding projection for storage-v2 render objects."""

from __future__ import annotations

import asyncio
import base64
import logging
import os
from dataclasses import replace
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from uuid import UUID
from uuid import uuid4

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.embedding_space import EMBEDDING_PROJECTOR_ID
from zerg.provider_contract.internal_sessions import SYNTHETIC_BENCH_PROJECTS
from zerg.runtime_boot import RUNTIME_BOOT_ID
from zerg.schemas.history_import import history_import_is_drained
from zerg.services.agent_heartbeat_health import DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
from zerg.services.agent_heartbeat_health import machine_transport_health_from_catalog_rows
from zerg.services.local_embedder import LocalEmbedderUnavailable
from zerg.services.local_embedder import RemoteEmbedder
from zerg.services.local_embedder import get_local_embedder
from zerg.services.local_embedder import request_local_embedder_initialization
from zerg.services.session_processing.embeddings import EMBEDDING_BATCH_SIZE
from zerg.services.session_processing.embeddings import EMBEDDING_MAX_CHUNKS_PER_PASS
from zerg.services.session_processing.embeddings import content_hash
from zerg.services.session_processing.embeddings import embedding_to_bytes
from zerg.services.session_processing.embeddings import iter_turn_chunks

logger = logging.getLogger(__name__)
PROJECTOR = EMBEDDING_PROJECTOR_ID
SOURCE_PAGE_SIZE = 1_000
# See search_v2_projector: catalogd is a single writer, and idle claim polling
# is still write traffic. One worker kept interactive reads available during
# the full hosted corpus projection; higher concurrency remains an explicit
# bounded-repair override.
PROJECTOR_WORKERS = max(1, int(os.getenv("LONGHOUSE_EMBEDDING_PROJECTOR_WORKERS", "1")))
# Claim a small batch so independent sessions can prepare and overlap their
# source reads, model calls, and publication refreshes. The model remains
# process-wide serialized; the overlap is what lets searchd coalesce the
# resident-index refresh instead of rebuilding once per session.
PROJECTOR_CLAIM_BATCH = max(1, int(os.getenv("LONGHOUSE_EMBEDDING_PROJECTOR_CLAIM_BATCH", "4")))
PROJECTOR_IDLE_POLL_SECONDS = 5.0
PROJECTOR_LEASE_SECONDS = max(300, int(os.getenv("LONGHOUSE_EMBEDDING_PROJECTOR_LEASE_SECONDS", "900")))
# Embeddings derive from transcripts and can be rebuilt at any time; the
# transcripts are the only copy. One document pass holds four threads for about
# 1.4 s, which on a 6-CPU tenant is most of the box, so while a machine is
# actively moving its history in, the projector waits rather than compete with
# the import. A paused, blocked or offline import is not moving data and does
# not hold semantic search back.
IMPORT_YIELD_STATES = frozenset({"importing", "backpressured"})
IMPORT_YIELD_RECHECK_SECONDS = 15.0
IMPORT_YIELD_MIN_OUTBOX_BYTES = 1_048_576
IMPORT_YIELD_WARN_AFTER_SECONDS = 900.0
STORE_BINDING_RECHECK_SECONDS = 60.0
# Projects whose sessions are machine-generated load-test fixtures rather than
# work anyone will ever recall. Matching on project name is weaker than a flag on
# the session record would be; it is what the bench harness actually distinguishes
# itself by today (it writes under /tmp/longhouse-bench), and a stray real project
# with this name would only lose semantic recall, not correctness.


class EmbeddingPublicationPending(RuntimeError):
    """The catalog snapshot is newer than the generation published by searchd."""


def _machine_has_active_import_work(summary: object) -> bool:
    """Return True only while a machine's history import still has data to move.

    A machine whose progress counters show zero remaining bytes, records, and
    provider units (with no large bulk outbox queued) is not moving history
    even if an older engine left `state == "importing"` due to an unknown
    provider unit. Yielding to a zero-work state stalls semantic search
    indefinitely.
    """
    history = getattr(summary, "history_import", None)
    if history is None or history.state not in IMPORT_YIELD_STATES or history_import_is_drained(history):
        return False
    progress = history.progress
    if progress is None:
        return True
    if (
        progress.remaining_source_bytes > 0
        or progress.remaining_records > 0
        or progress.pending_outbox_bytes >= IMPORT_YIELD_MIN_OUTBOX_BYTES
    ):
        return True
    return any(provider.remaining_units > 0 for provider in progress.providers)


class EmbeddingsV2Projector:
    def __init__(
        self,
        *,
        catalog: CatalogClient,
        search: CatalogClient,
        worker_id: str | None = None,
    ) -> None:
        self.catalog = catalog
        self.search = search
        self.worker_id = worker_id or f"embeddings-v2:{RUNTIME_BOOT_ID}"
        self._bound_store_id: str | None = None
        self._bound_checked_at: datetime | None = None
        self._import_checked_at: datetime | None = None
        self._import_active = False
        self._import_yield_started_at: datetime | None = None
        self._import_yield_warned = False

    async def run_once(self, *, limit: int = 4, now: datetime | None = None) -> int:
        observed_at = now or datetime.now(UTC)
        if await self._history_import_active(observed_at):
            return 0
        await self._ensure_store_binding(observed_at)
        claim_token = str(uuid4())
        claim = await self.catalog.call(
            "projector.state.claim.v2",
            {
                "projector": PROJECTOR,
                "worker_id": self.worker_id,
                "claim_token": claim_token,
                "now": observed_at.isoformat(),
                "lease_seconds": PROJECTOR_LEASE_SECONDS,
                "limit": limit,
            },
        )
        states = claim.get("claimed")
        if not isinstance(states, list):
            raise ValueError("catalog returned invalid embedding claims")
        await asyncio.gather(*(self._run_claim(state, claim_token) for state in states))
        return len(states)

    async def _history_import_active(self, observed_at: datetime) -> bool:
        checked_at = self._import_checked_at
        if checked_at is not None and (observed_at - checked_at).total_seconds() < IMPORT_YIELD_RECHECK_SECONDS:
            return self._import_active
        importing: list[str] = []
        payload: dict = {}
        try:
            owner = await self.catalog.call("auth.owner.get.v2", {})
            if owner.get("found") is True and owner.get("owner_id") is not None:
                payload = await self.catalog.call(
                    "machine.health.list.v2",
                    {"owner_id": int(owner["owner_id"]), "device_id": None, "recent_after": None, "limit": 100, "include_tokenless": False},
                )
        except (CatalogUnavailable, CatalogRemoteError) as exc:
            # Fail open: an unreadable import state must not stall rebuildable work.
            logger.warning("Embedding projection could not read history import state: %s", exc)
        if payload:
            summaries, _total = machine_transport_health_from_catalog_rows(payload.get("heartbeats", []), limit=100)
            importing = [
                summary.device_id
                for summary in summaries
                if _machine_has_active_import_work(summary)
                and not summary.is_offline
                and (observed_at - summary.last_heartbeat_at).total_seconds() <= DEFAULT_MACHINE_HEARTBEAT_STALE_AFTER_SECONDS
            ]
        active = bool(importing)
        if active != self._import_active:
            if active:
                self._import_yield_started_at = observed_at
                self._import_yield_warned = False
                logger.info("Embedding projection waiting for history import on %s", ", ".join(sorted(importing)))
            else:
                self._import_yield_started_at = None
                self._import_yield_warned = False
                logger.info("Embedding projection resuming: no history import in progress")
        elif (
            active
            and not self._import_yield_warned
            and self._import_yield_started_at is not None
            and (observed_at - self._import_yield_started_at).total_seconds() >= IMPORT_YIELD_WARN_AFTER_SECONDS
        ):
            self._import_yield_warned = True
            logger.warning(
                "Embedding projection has been waiting for history import on %s for %.0fs",
                ", ".join(sorted(importing)),
                (observed_at - self._import_yield_started_at).total_seconds(),
            )
        self._import_checked_at = observed_at
        self._import_active = active
        return active

    async def _ensure_store_binding(self, observed_at: datetime) -> None:
        if (
            self._bound_store_id is not None
            and self._bound_checked_at is not None
            and 0 <= (observed_at - self._bound_checked_at).total_seconds() < STORE_BINDING_RECHECK_SECONDS
        ):
            return
        ping = await self.search.call("search.ping.v2")
        store_id = _uuid(ping.get("store_id"))
        generation = ping.get("schema_generation")
        if not isinstance(generation, str) or not generation:
            raise ValueError("searchd omitted schema generation")
        if store_id != self._bound_store_id:
            await self.catalog.call(
                "projector.store.bind.v2",
                {"projector": PROJECTOR, "store_id": store_id, "schema_generation": generation, "observed_at": observed_at.isoformat()},
            )
            self._bound_store_id = store_id
        self._bound_checked_at = observed_at

    async def _run_claim(self, state: object, claim_token: str) -> None:
        session_id = state.get("session_id") if isinstance(state, dict) else None
        try:
            if not isinstance(state, dict):
                raise ValueError("catalog returned invalid embedding claim")
            session_id = _uuid(session_id)
            revision = int(str(state["claimed_revision"]))
            complete = await self._project(session_id=session_id, claimed_revision=revision)
            if not complete:
                failed_at = datetime.now(UTC)
                # Partial work is released promptly without increasing failure_count.
                await self.catalog.call(
                    "projector.state.fail.v2",
                    {
                        "projector": PROJECTOR,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": "partial_progress",
                        "error_message": "embedding pass reached chunk limit",
                        "failed_at": failed_at.isoformat(),
                        "retry_at": (failed_at + timedelta(seconds=1)).isoformat(),
                    },
                )
                return
            await self.catalog.call(
                "projector.state.complete.v2",
                {
                    "projector": PROJECTOR,
                    "session_id": session_id,
                    "claim_token": claim_token,
                    "completed_revision": revision,
                    "completed_at": datetime.now(UTC).isoformat(),
                },
            )
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            self._bound_checked_at = None
            # A loaded local model/output contract failure will produce the
            # identical result on every retry and is quarantined. A cold model
            # has an async initializer in flight and must release this claim
            # for a later attempt once that initializer succeeds.
            is_embedder_failure = isinstance(exc, LocalEmbedderUnavailable)
            is_cold_embedder = is_embedder_failure and exc.retryable
            is_permanent = is_embedder_failure and not is_cold_embedder
            is_publication_pending = isinstance(exc, EmbeddingPublicationPending)
            if isinstance(session_id, str):
                failures = int(state.get("failure_count", 0)) if isinstance(state, dict) else 0
                failed_at = datetime.now(UTC)
                retry_delay = timedelta(seconds=min(300, 5 * 2 ** min(failures, 6)))
                error_code = (
                    "embedding_config_permanent"
                    if is_permanent
                    else "search_publication_pending"
                    if is_publication_pending
                    else "embedding_projection_failed"
                )
                await self.catalog.call(
                    "projector.state.fail.v2",
                    {
                        "projector": PROJECTOR,
                        "session_id": session_id,
                        "claim_token": claim_token,
                        "error_code": error_code,
                        "error_message": str(exc)[:2048] or type(exc).__name__,
                        "failed_at": failed_at.isoformat(),
                        "retry_at": (failed_at.isoformat() if is_permanent else (failed_at + retry_delay).isoformat()),
                    },
                )
            (logger.error if is_permanent else logger.warning)("Embedding projection failed session=%s error=%s", session_id, exc)

    async def _project(self, *, session_id: str, claimed_revision: int) -> bool:
        from zerg.models_config import get_embedding_space_config

        config = get_embedding_space_config()
        # Only the snapshot's header is needed here. The id listing answers it
        # with one narrow scan; the manifest listing counted the whole
        # snapshot and then scanned it again for one row.
        snapshot = await self.catalog.call(
            "storage.session.render_objects.ids.v2",
            {
                "session_id": session_id,
                "generation_id": None,
                "snapshot_revision": claimed_revision,
                "after_object_id": None,
                "limit": 1,
            },
        )
        if snapshot.get("deleted") is True or snapshot.get("retired") is True:
            await self.search.call("search.session.delete.v2", {"session_id": session_id})
            return True
        if snapshot.get("found") is not True or str(snapshot.get("snapshot_revision")) != str(claimed_revision):
            raise ValueError("catalog render snapshot is unavailable or drifted")
        if snapshot.get("generation_id") is None:
            return True
        generation_id = _uuid(snapshot.get("generation_id"))
        published_revision = claimed_revision
        snapshot_session = snapshot.get("session")
        if not isinstance(snapshot_session, dict) or not isinstance(snapshot_session.get("owner_id"), str):
            raise ValueError("catalog omitted embedding session owner")
        if snapshot_session.get("project") in SYNTHETIC_BENCH_PROJECTS:
            # Load-test payloads are byte-identical across thousands of sessions,
            # so they cluster in the vector space and occupy top-k slots against
            # real queries. They also ran under ordinary environments (`local`,
            # `runnervm*`), so the query-time environment filter cannot exclude
            # them. Keeping them out of the index is cheaper and more honest than
            # filtering them at read time.
            await self.search.call("search.session.delete.v2", {"session_id": session_id})
            return True
        expected_owner_id = snapshot_session["owner_id"]
        try:
            embedder = get_local_embedder()
        except LocalEmbedderUnavailable as exc:
            if exc.retryable:
                request_local_embedder_initialization()
            raise
        records: list[dict[str, object]] = []
        owner_id: str | None = None
        provider: str | None = None
        expected_events: int | None = None
        after = None
        while True:
            page = await self.search.call(
                "search.embedding.source.v2",
                {
                    "session_id": session_id,
                    "expected_generation_id": generation_id,
                    "expected_revision": str(published_revision) if published_revision is not None else None,
                    "after": after,
                    "limit": SOURCE_PAGE_SIZE,
                },
            )
            if page.get("found") is not True:
                raise EmbeddingPublicationPending("searchd has not published this render generation")
            page_generation = _uuid(page.get("generation_id"))
            page_revision = _revision(page.get("revision"))
            page_owner = page.get("owner_id")
            page_provider = page.get("provider")
            page_event_count = page.get("event_count")
            page_records = page.get("records")
            if (
                not isinstance(page_owner, str)
                or not page_owner
                or not isinstance(page_provider, str)
                or not page_provider
                or type(page_event_count) is not int
                or page_event_count < 0
                or not isinstance(page_records, list)
            ):
                raise ValueError("searchd returned invalid embedding source metadata")
            if owner_id is None:
                owner_id = page_owner
                provider = page_provider
                expected_events = page_event_count
            if (
                page_generation != generation_id
                or page_revision != published_revision
                or page_owner != expected_owner_id
                or (owner_id is not None and page_owner != owner_id)
                or page_provider != provider
                or page_event_count != expected_events
            ):
                raise ValueError("searchd embedding source identity drifted")
            records.extend(_embedding_source_records(page_records))
            if type(page.get("has_more")) is not bool:
                raise ValueError("searchd returned invalid embedding source pagination")
            if page["has_more"] is not True:
                break
            if not page_records:
                raise ValueError("searchd returned an empty truncated embedding source page")
            next_cursor = page.get("next_cursor")
            if not isinstance(next_cursor, list) or len(next_cursor) != 8 or next_cursor == after:
                raise ValueError("searchd returned an invalid embedding source cursor")
            after = next_cursor
        if len(records) != expected_events:
            raise ValueError("searchd embedding source event count is inconsistent")
        assert owner_id is not None and provider is not None
        for index, record in enumerate(records):
            record["id"] = index
        # Budget with the model's own tokenizer so the text hashed here is
        # exactly the text the model reads. Run off the event loop so remote
        # embedder truncation calls never stall concurrent API requests.
        if isinstance(embedder, RemoteEmbedder):
            chunks = await asyncio.to_thread(
                lambda: list(iter_turn_chunks(records, provider=provider, truncate_to_budget=lambda text: (text, False)))
            )
            budgeted = await asyncio.to_thread(embedder.truncate_documents, [chunk.text for chunk in chunks])
            chunks = [replace(chunk, text=text, content_hash=content_hash(text)) for chunk, (text, _) in zip(chunks, budgeted)]
            truncated_count = sum(truncated for _, truncated in budgeted)
            if truncated_count:
                logger.info("Embedding chunker truncated %d of %d episodes", truncated_count, len(chunks))
        else:
            chunks = await asyncio.to_thread(
                lambda: list(iter_turn_chunks(records, provider=provider, truncate_to_budget=embedder.truncate_document))
            )
        hashes_result = await self.search.call(
            "search.embedding.hashes.v2", {"session_id": session_id, "model": config.model, "dims": config.dims}
        )
        published_generation = hashes_result.get("published_generation_id")
        published_revision_value = hashes_result.get("published_revision")
        if published_generation != generation_id or published_revision_value != str(published_revision):
            raise EmbeddingPublicationPending("searchd has not published this render generation")
        hashes = {int(key): value for key, value in (hashes_result.get("hashes") or {}).items() if isinstance(value, str)}
        all_missing = [chunk for chunk in chunks if hashes.get(chunk.chunk_index) != chunk.content_hash]
        reused = [
            {
                "episode_ordinal": chunk.chunk_index,
                "event_index_start": chunk.event_index_start,
                "event_index_end": chunk.event_index_end,
                "start_order_time_us": _record_order_time(records, chunk.source_event_id_start),
                "content_hash": chunk.content_hash,
            }
            for chunk in chunks
            if hashes.get(chunk.chunk_index) == chunk.content_hash
        ]
        missing = all_missing[: max(1, EMBEDDING_MAX_CHUNKS_PER_PASS)]
        complete = len(all_missing) == len(missing)
        # `desired_ordinals` is every episode this session should currently have,
        # including ones whose hash already matched and were therefore never
        # sent as `episodes` in any batch below. The searchd write handler only
        # deletes stale episode_embeddings rows on a `complete=True` call, using
        # this list (not the batch's own `episodes`) to decide what to keep --
        # otherwise "complete" on a partial batch would delete every chunk not
        # rewritten in that exact call, including already-current ones.
        desired_ordinals = [chunk.chunk_index for chunk in chunks]
        batches = [missing[start : start + max(1, EMBEDDING_BATCH_SIZE)] for start in range(0, len(missing), max(1, EMBEDDING_BATCH_SIZE))]
        for index, batch in enumerate(batches):
            is_last_batch = complete and index == len(batches) - 1
            vectors = await asyncio.to_thread(embedder.embed_documents, [chunk.text for chunk in batch])
            await self.search.call(
                "search.embedding.write.v2",
                {
                    "session_id": session_id,
                    "owner_id": owner_id,
                    "generation_id": generation_id,
                    "revision": str(published_revision),
                    "model": config.model,
                    "dims": config.dims,
                    "complete": is_last_batch,
                    "desired_episode_ordinals": desired_ordinals if is_last_batch else None,
                    "reused_episodes": reused if is_last_batch else [],
                    "episodes": [
                        {
                            "episode_ordinal": chunk.chunk_index,
                            "event_index_start": chunk.event_index_start,
                            "event_index_end": chunk.event_index_end,
                            # Clean-message indices are unresolvable outside this
                            # module. The chunker hands back the source record id
                            # of the episode's first event, and the ids assigned
                            # above are positions in `records`, so the record's
                            # own order time is the locator searchd can use to
                            # place the episode in the published generation.
                            "start_order_time_us": _record_order_time(records, chunk.source_event_id_start),
                            "content_hash": chunk.content_hash,
                            "embedding": base64.b64encode(embedding_to_bytes(vector)).decode("ascii"),
                        }
                        for chunk, vector in zip(batch, vectors, strict=True)
                    ],
                },
            )
        if complete and not missing:
            await self.search.call(
                "search.embedding.write.v2",
                {
                    "session_id": session_id,
                    "owner_id": owner_id,
                    "generation_id": generation_id,
                    "revision": str(published_revision),
                    "model": config.model,
                    "dims": config.dims,
                    "complete": True,
                    "desired_episode_ordinals": desired_ordinals,
                    "reused_episodes": reused,
                    "episodes": [],
                },
            )
        return complete


def _record_order_time(records: list[dict], record_index: object) -> int | None:
    """Order time of the record a chunk starts at, or None if it cannot be placed.

    ``record_index`` is a position in the sorted ``records`` list because the
    caller stamps ``record["id"] = index`` before chunking. Returning None on a
    miss is deliberate: an unplaceable episode must report unavailable evidence
    rather than borrow some other event's position.
    """

    if not isinstance(record_index, int) or isinstance(record_index, bool):
        return None
    if record_index < 0 or record_index >= len(records):
        return None
    return int(records[record_index]["timestamp"])


def _embedding_source_records(value: list[object]) -> list[dict[str, object]]:
    expected = {
        "timestamp",
        "machine_id",
        "provider",
        "opaque_source_id",
        "source_epoch",
        "source_position",
        "event_subordinal",
        "role",
        "content_text",
        "interaction_kind",
        "tool_name",
        "tool_output_text",
    }
    parsed: list[dict[str, object]] = []
    for record in value:
        if not isinstance(record, dict) or set(record) != expected:
            raise ValueError("searchd embedding source record fields are invalid")
        if (
            type(record["timestamp"]) is not int
            or type(record["source_position"]) is not int
            or type(record["event_subordinal"]) is not int
            or not all(
                isinstance(record[field], str) and bool(record[field])
                for field in ("machine_id", "provider", "opaque_source_id", "source_epoch", "role", "interaction_kind")
            )
        ):
            raise ValueError("searchd embedding source record identity is invalid")
        _uuid(record["source_epoch"])
        for field in ("content_text", "tool_name", "tool_output_text"):
            if record[field] is not None and not isinstance(record[field], str):
                raise ValueError("searchd embedding source record text is invalid")
        parsed.append(dict(record))
    return parsed


def _uuid(value: object) -> str:
    parsed = UUID(str(value))
    if str(parsed) != value:
        raise ValueError("UUID is not canonical")
    return str(parsed)


def _revision(value: object) -> int:
    if not isinstance(value, str) or not value.isdecimal() or int(value) >= 1 << 63:
        raise ValueError("revision is invalid")
    return int(value)


_task: asyncio.Task[None] | None = None


async def _run_worker(projector: EmbeddingsV2Projector) -> None:
    while True:
        try:
            await asyncio.sleep(0 if await projector.run_once(limit=PROJECTOR_CLAIM_BATCH) else PROJECTOR_IDLE_POLL_SECONDS)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("Embedding projector tick failed")
            await asyncio.sleep(1)


async def _run_forever(projector: EmbeddingsV2Projector, *, worker_count: int = PROJECTOR_WORKERS) -> None:
    await asyncio.gather(*(_run_worker(projector) for _ in range(max(1, worker_count))))


def start_embeddings_v2_projector() -> bool:
    global _task
    if _task is not None and not _task.done():
        return True
    from zerg.services.catalogd_supervisor import get_catalogd_projector_client
    from zerg.services.searchd_supervisor import get_searchd_projector_client

    catalog = get_catalogd_projector_client()
    search = get_searchd_projector_client()
    if catalog is None or search is None:
        return False
    _task = asyncio.create_task(
        _run_forever(
            EmbeddingsV2Projector(
                catalog=catalog,
                search=search,
            )
        ),
        name="embeddings-v2-projector",
    )
    return True


async def stop_embeddings_v2_projector() -> None:
    global _task
    if _task is not None:
        _task.cancel()
        try:
            await _task
        except asyncio.CancelledError:
            pass
    _task = None
