"""Coalesced render-to-search projection for storage-v2 sessions."""

from __future__ import annotations

import asyncio
import logging
import os
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any
from uuid import UUID
from uuid import uuid4

from zerg.catalogd.client import CatalogClient
from zerg.provider_contract.session_visibility_policy import evaluate_origin_visibility
from zerg.provider_contract.session_visibility_policy import facts_from_row
from zerg.provider_contract.session_visibility_policy import visible_in_test_scope
from zerg.runtime_boot import RUNTIME_BOOT_ID
from zerg.searchd.constants import object_set_hash
from zerg.searchd.hydration import format_tool_input_text
from zerg.services.history_import_gate import DERIVED_MAX_YIELD_SECONDS
from zerg.services.history_import_gate import HistoryImportGate
from zerg.services.render_object_workers import RenderObjectWorkerPool
from zerg.services.render_object_workers import get_render_object_worker_pool
from zerg.services.searchd_supervisor import get_searchd_projector_client
from zerg.storage_v2.render_objects import RenderObjectCorruptError

logger = logging.getLogger(__name__)

PROJECTOR = "search-v2"
# Manifests (and object decodes) per catalog read, for objects searchd lacks.
PAGE_SIZE = 100
# Objects of one read page go to searchd in one transaction (one FTS segment,
# one commit) until their text would pass this many UTF-8 bytes. The RPC frame
# limit is 8 MiB and JSON escaping at most doubles text that is all quotes,
# backslashes or newlines, so 3 MiB leaves room. An object larger than the
# budget goes alone, as before batching.
INDEX_BATCH_TEXT_BYTES = 3 * 1024 * 1024
# Snapshot ids per catalog read (the catalog's cap). One page covers every
# session on the dogfood catalog, whose largest generation holds 13.9k live
# objects.
ID_PAGE_SIZE = 20_000
# Ids per searchd reuse call, which is one write transaction (it writes only
# objects that join or leave). When every membership was rewritten per
# revision, a whole 14.7k snapshot in one call held the writer for 0.2-0.6 s.
REUSE_BATCH_SIZE = 2_000
# catalogd is a deliberate single writer. Multiple idle workers each poll the
# claim ledger twice per second, so a default of four created enough write
# pressure to starve interactive search reads on the production corpus even at
# zero lag. Operators can raise this for a bounded repair, but the steady-state
# default must preserve the user-facing lane.
PROJECTOR_WORKERS = max(1, int(os.getenv("LONGHOUSE_SEARCH_PROJECTOR_WORKERS", "1")))
PROJECTOR_IDLE_POLL_SECONDS = 5.0
STORE_BINDING_RECHECK_SECONDS = 60.0
# Production has sessions with more than 1,500 immutable render objects. A
# complete fenced pass over those objects can exceed 15 minutes under ordinary
# catalog/search contention, so a shorter lease lets another worker reclaim the
# row and invalidate the original completion token while useful work is still
# running. Keep the lease longer than the measured full-session pass.
PROJECTOR_LEASE_SECONDS = max(3_600, int(os.getenv("LONGHOUSE_SEARCH_PROJECTOR_LEASE_SECONDS", "3600")))


class SearchProjectionError(RuntimeError):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


class SearchV2Projector:
    def __init__(
        self,
        *,
        catalog: CatalogClient,
        search: CatalogClient,
        render_workers: RenderObjectWorkerPool,
        worker_id: str | None = None,
        import_gate: HistoryImportGate | None = None,
    ) -> None:
        self.catalog = catalog
        self.search = search
        self.render_workers = render_workers
        self.worker_id = worker_id or f"search-v2:{RUNTIME_BOOT_ID}"
        self.import_gate = import_gate
        self._bound_store_id: str | None = None
        self._bound_checked_at: datetime | None = None

    async def run_once(self, *, limit: int = 4, now: datetime | None = None) -> int:
        observed_at = now or datetime.now(UTC)
        # Search is derived and rebuilt at will; its render reads share the
        # import's repair workers and its claims the catalog writer, so a
        # first import goes first (history_import_gate).
        if self.import_gate is not None and await self.import_gate.active(observed_at):
            return 0
        await self._ensure_store_binding(observed_at=observed_at)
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
            raise SearchProjectionError("invalid_catalog_response", "catalog returned an invalid projector claim")
        await asyncio.gather(*(self._run_claim(state, claim_token=claim_token) for state in states))
        return len(states)

    async def _ensure_store_binding(self, *, observed_at: datetime) -> None:
        if (
            self._bound_store_id is not None
            and self._bound_checked_at is not None
            and 0 <= (observed_at - self._bound_checked_at).total_seconds() < STORE_BINDING_RECHECK_SECONDS
        ):
            return
        ping = await self.search.call("search.ping.v2")
        store_id = _uuid(ping.get("store_id"), "store_id")
        schema_generation = ping.get("schema_generation")
        if not isinstance(schema_generation, str) or not schema_generation:
            raise SearchProjectionError("invalid_search_response", "searchd omitted its schema generation")
        if store_id == self._bound_store_id:
            self._bound_checked_at = observed_at
            return
        await self.catalog.call(
            "projector.store.bind.v2",
            {
                "projector": PROJECTOR,
                "store_id": store_id,
                "schema_generation": schema_generation,
                "observed_at": observed_at.isoformat(),
            },
        )
        self._bound_store_id = store_id
        self._bound_checked_at = observed_at

    async def _run_claim(self, state: object, *, claim_token: str) -> None:
        try:
            if not isinstance(state, dict):
                raise SearchProjectionError("invalid_catalog_response", "catalog returned an invalid projector row")
            session_id = _uuid(state.get("session_id"), "session_id")
            claimed_revision = _revision(state.get("claimed_revision"), "claimed_revision")
            await self._project(session_id=session_id, claimed_revision=claimed_revision)
            await self.catalog.call(
                "projector.state.complete.v2",
                {
                    "projector": PROJECTOR,
                    "session_id": session_id,
                    "claim_token": claim_token,
                    "completed_revision": claimed_revision,
                    "completed_at": datetime.now(UTC).isoformat(),
                },
            )
        except asyncio.CancelledError:
            raise
        except Exception as exc:
            self._bound_checked_at = None
            failure_count = int(state.get("failure_count", 0)) if isinstance(state, dict) else 0
            retry_seconds = min(300, 5 * (2 ** min(failure_count, 6)))
            if isinstance(exc, RenderObjectCorruptError):
                code = "render_object_permanent"
            else:
                code = exc.code if isinstance(exc, SearchProjectionError) else "projection_failed"
            message = str(exc)[:2_048] or type(exc).__name__
            session_value = state.get("session_id") if isinstance(state, dict) else None
            if isinstance(session_value, str):
                failed_at = datetime.now(UTC)
                await self.catalog.call(
                    "projector.state.fail.v2",
                    {
                        "projector": PROJECTOR,
                        "session_id": session_value,
                        "claim_token": claim_token,
                        "error_code": code,
                        "error_message": message,
                        "failed_at": failed_at.isoformat(),
                        "retry_at": (
                            failed_at.isoformat()
                            if code.endswith("_permanent")
                            else (failed_at + timedelta(seconds=retry_seconds)).isoformat()
                        ),
                    },
                )
            logger.warning("Search-v2 projection failed session=%s code=%s error=%s", session_value, code, message)

    async def _project(self, *, session_id: str, claimed_revision: int) -> None:
        # One revision reads, from the catalog, the frozen snapshot's ids (one
        # narrow listing) and manifests only for the objects searchd does not
        # already hold; searchd admits every id it holds under this generation
        # in calls of 2,000. Paging whole manifests 100 at a time cost a
        # 14.7k-object session about 150 catalog reads per revision. The
        # published set is still exactly the catalog's snapshot: searchd
        # checks the full id set's hash, count and event total at publish.
        #
        # A pure commit_seq delta (objects newer than the last published
        # revision) would skip even the id listing, but it is not safe: a host
        # rebuild replaces an object's id in place, so the old id leaves the
        # snapshot without any retirement row to say so.
        generation_id: str | None = None
        after_object_id: str | None = None
        expected_objects: int | None = None
        expected_events: int | None = None
        session: dict[str, Any] | None = None
        object_ids: list[str] = []
        missing: list[str] = []
        indexed_events = 0
        reuse_after: str | None = None
        while True:
            page = await self.catalog.call(
                "storage.session.render_objects.ids.v2",
                {
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "snapshot_revision": claimed_revision,
                    "after_object_id": after_object_id,
                    "limit": ID_PAGE_SIZE,
                },
            )
            if page.get("deleted") is True or page.get("retired") is True:
                await self.search.call("search.session.delete.v2", {"session_id": session_id})
                return
            generation_id, session, expected_objects, expected_events = self._check_snapshot_page(
                page,
                claimed_revision=claimed_revision,
                generation_id=generation_id,
                session=session,
                expected=(expected_objects, expected_events),
            )
            page_ids = page.get("object_ids")
            if not isinstance(page_ids, list):
                raise SearchProjectionError("invalid_catalog_response", "catalog returned invalid render object ids")
            page_object_ids = [_hash(object_id, "object_id") for object_id in page_ids]
            for object_id in page_object_ids:
                if object_ids and object_id <= object_ids[-1]:
                    raise SearchProjectionError("invalid_catalog_response", "render object page is not strictly ordered")
                object_ids.append(object_id)
            # Render objects are content-addressed, so an object searchd already
            # has under this generation is byte-identical: keeping it costs a
            # read, where re-deriving it costs a storage read and a decode. Only
            # the remainder needs its manifest. Batches cover the sorted id
            # list end to end, so searchd can tell which of its members are no
            # longer listed: each call owns (after_object_id, last id], and the
            # final call runs to the end (an empty snapshot sends one empty,
            # final batch).
            final_page = page.get("has_more") is not True
            batches = [page_object_ids[start : start + REUSE_BATCH_SIZE] for start in range(0, len(page_object_ids), REUSE_BATCH_SIZE)]
            if not batches and final_page:
                batches = [[]]
            for number, reuse_batch in enumerate(batches):
                reuse = await self.search.call(
                    "search.index.objects.reuse.v2",
                    {
                        "session_id": session_id,
                        "generation_id": generation_id,
                        "desired_revision": str(claimed_revision),
                        "object_ids": reuse_batch,
                        "after_object_id": reuse_after,
                        "through_end": final_page and number == len(batches) - 1,
                    },
                )
                if reuse_batch:
                    reuse_after = reuse_batch[-1]
                reused = reuse.get("reused")
                if not isinstance(reused, dict):
                    raise SearchProjectionError("invalid_search_response", "searchd returned an invalid object reuse map")
                for object_id in reuse_batch:
                    if object_id in reused:
                        indexed_events += int(reused[object_id])
                    else:
                        missing.append(object_id)
            if page.get("has_more") is not True:
                break
            if not page_object_ids:
                raise SearchProjectionError("invalid_catalog_response", "catalog returned an empty truncated page")
            after_object_id = object_ids[-1]

        assert generation_id is not None and session is not None
        for start in range(0, len(missing), PAGE_SIZE):
            wanted = missing[start : start + PAGE_SIZE]
            read = await self.catalog.call(
                "storage.session.render_objects.read.v2",
                {
                    "session_id": session_id,
                    "generation_id": generation_id,
                    "snapshot_revision": claimed_revision,
                    "object_ids": wanted,
                },
            )
            if read.get("deleted") is True or read.get("retired") is True:
                await self.search.call("search.session.delete.v2", {"session_id": session_id})
                return
            if read.get("found") is not True or str(read.get("snapshot_revision")) != str(claimed_revision):
                raise SearchProjectionError("revision_drift", "catalog changed the claimed projector revision")
            if read.get("generation_id") != generation_id:
                raise SearchProjectionError("generation_drift", "render generation changed during frozen projection")
            objects = read.get("objects")
            if not isinstance(objects, list):
                raise SearchProjectionError("invalid_catalog_response", "catalog returned invalid render objects")
            by_id = {
                _hash(manifest.get("object_id") if isinstance(manifest, dict) else None, "object_id"): manifest for manifest in objects
            }
            if set(by_id) != set(wanted):
                # An id listed a moment ago is no longer in the frozen snapshot:
                # a host rebuild replaced it. Retry the claim from a new listing.
                raise SearchProjectionError("revision_drift", "render snapshot objects changed during projection")
            batch: list[dict[str, Any]] = []
            batch_bytes = 0
            for object_id in wanted:
                params = await self._index_object_params(
                    manifest=by_id[object_id],
                    session_id=session_id,
                    generation_id=generation_id,
                    claimed_revision=claimed_revision,
                    session=session,
                )
                size = _record_text_bytes(params["records"])
                if batch and batch_bytes + size > INDEX_BATCH_TEXT_BYTES:
                    await self.search.call("search.index.objects.v2", {"objects": batch})
                    batch, batch_bytes = [], 0
                batch.append(params)
                batch_bytes += size
                indexed_events += len(params["records"])
            if batch:
                await self.search.call("search.index.objects.v2", {"objects": batch})

        if len(object_ids) != expected_objects or indexed_events != expected_events:
            raise SearchProjectionError("projection_lag", "render object coverage does not match the frozen manifest")
        owner_id = session.get("owner_id")
        if owner_id is None:
            raise SearchProjectionError("owner_missing", "storage session has no owner for search isolation")
        visibility = evaluate_origin_visibility(
            facts_from_row(
                session,
                primary_thread_is_worker_only=bool(session.get("primary_thread_is_worker_only")),
            )
        )
        published = await self.search.call(
            "search.index.publish.v2",
            {
                "session_id": session_id,
                "generation_id": generation_id,
                "owner_id": str(owner_id),
                "desired_revision": str(claimed_revision),
                "object_count": len(object_ids),
                "object_set_hash": object_set_hash(object_ids),
                "event_count": indexed_events,
                "project": session.get("project"),
                "provider": session["provider"],
                "environment": session["environment"],
                "device_id": session.get("device_id"),
                "cwd": session.get("cwd"),
                "git_repo": session.get("git_repo"),
                "started_at": session["started_at"],
                "hidden_from_default_timeline": bool(session.get("hidden_from_default_timeline", False)),
                "test_scope_visible": visible_in_test_scope(visibility),
                "origin_kind": session.get("origin_kind"),
                "user_hidden_from_timeline": bool(session.get("user_hidden_from_timeline", False)),
                "source_commit_seq": int(session.get("commit_seq") or 0),
                "tombstoned": False,
            },
        )
        if published.get("published") is not True:
            raise SearchProjectionError("projection_lag", "searchd did not publish the exact render object set")

    @staticmethod
    def _check_snapshot_page(
        page: dict[str, Any],
        *,
        claimed_revision: int,
        generation_id: str | None,
        session: dict[str, Any] | None,
        expected: tuple[int | None, int | None],
    ) -> tuple[str, dict[str, Any], int, int]:
        if page.get("found") is not True:
            raise SearchProjectionError("session_missing", "storage session is not available for projection")
        if str(page.get("snapshot_revision")) != str(claimed_revision):
            raise SearchProjectionError("revision_drift", "catalog changed the claimed projector revision")
        page_generation = _uuid(page.get("generation_id"), "generation_id")
        object_count = _count(page.get("snapshot_object_count"), "snapshot_object_count")
        event_count = _count(page.get("snapshot_event_count"), "snapshot_event_count")
        if generation_id is None:
            session_value = page.get("session")
            if not isinstance(session_value, dict):
                raise SearchProjectionError("invalid_catalog_response", "catalog omitted storage session facts")
            return page_generation, session_value, object_count, event_count
        if page_generation != generation_id:
            raise SearchProjectionError("generation_drift", "render generation changed during frozen projection")
        if (object_count, event_count) != expected:
            raise SearchProjectionError("revision_drift", "render snapshot counts changed during projection")
        assert session is not None
        return generation_id, session, object_count, event_count

    async def _index_object_params(
        self,
        *,
        manifest: object,
        session_id: str,
        generation_id: str,
        claimed_revision: int,
        session: dict[str, Any],
    ) -> dict[str, Any]:
        if not isinstance(manifest, dict):
            raise SearchProjectionError("invalid_catalog_response", "render manifest row is invalid")
        object_id = _hash(manifest.get("object_id"), "object_id")
        object_hash = _hash(manifest.get("object_hash"), "object_hash")
        object_path = manifest.get("object_path")
        if not isinstance(object_path, str) or not object_path:
            raise SearchProjectionError("invalid_catalog_response", "render object path is invalid")
        decoded = await self.render_workers.read(object_path, object_hash, lane="background")
        spec = decoded.spec
        if str(spec.session_id) != session_id or str(spec.render_generation) != generation_id or decoded.object_hash != object_id:
            raise SearchProjectionError("render_corrupt", "render object identity does not match its catalog manifest")
        # Search indexes the object's stored kinds and never opens raw; the
        # semantic projector and `db semantic-backfill` raise old objects.
        records = [
            {
                "event_id": record.event_id,
                "record_ordinal": ordinal,
                "order_time_us": record.order_time_us,
                "source_position": record.source_position,
                "event_subordinal": record.event_subordinal,
                "role": record.role,
                "interaction_kind": getattr(record, "interaction_kind", None),
                "content_text": record.content_text,
                "tool_name": record.tool_name,
                "tool_input_text": format_tool_input_text(getattr(record, "tool_input_json", None)),
                "tool_output_text": record.tool_output_text,
                "tool_call_id": record.tool_call_id,
                "thread_id": record.thread_id,
                "branch_kind": record.branch_kind,
            }
            for ordinal, record in enumerate(spec.records)
        ]
        return {
            "session_id": session_id,
            "generation_id": generation_id,
            "object_id": object_id,
            "desired_revision": str(claimed_revision),
            "provider": spec.provider,
            "machine_id": spec.machine_id,
            "project": session.get("project"),
            "environment": session["environment"],
            "cwd": session.get("cwd"),
            "git_repo": session.get("git_repo"),
            "opaque_source_id": spec.opaque_source_id,
            "source_epoch": str(spec.source_epoch),
            "records": records,
        }


def _record_text_bytes(records: list[dict[str, Any]]) -> int:
    total = 0
    for record in records:
        for field in ("content_text", "tool_input_text", "tool_output_text"):
            value = record.get(field)
            if isinstance(value, str):
                total += len(value.encode("utf-8"))
    return total + 256 * len(records)


def _uuid(value: object, field: str) -> str:
    try:
        parsed = UUID(str(value))
    except ValueError as exc:
        raise SearchProjectionError("invalid_catalog_response", f"{field} is not a UUID") from exc
    if str(parsed) != value:
        raise SearchProjectionError("invalid_catalog_response", f"{field} is not canonical")
    return str(parsed)


def _revision(value: object, field: str) -> int:
    if not isinstance(value, str) or not value.isdecimal() or not 0 <= int(value) < 1 << 63:
        raise SearchProjectionError("invalid_catalog_response", f"{field} is invalid")
    return int(value)


def _count(value: object, field: str) -> int:
    if type(value) is not int or not 0 <= value <= 1_000_000_000:
        raise SearchProjectionError("invalid_catalog_response", f"{field} is invalid")
    return value


def _hash(value: object, field: str) -> str:
    if not isinstance(value, str) or len(value) != 64 or any(char not in "0123456789abcdef" for char in value):
        raise SearchProjectionError("invalid_catalog_response", f"{field} is invalid")
    return value


_task: asyncio.Task[None] | None = None


async def _run_worker(projector: SearchV2Projector) -> None:
    while True:
        try:
            claimed = await projector.run_once(limit=1)
            # An empty claim still opens catalogd's single-writer transaction.
            # Polling it twice per second kept catalogd CPU-bound on an idle
            # corpus and starved interactive search. Once work exists we drain
            # continuously; only the zero-work steady state backs off.
            await asyncio.sleep(0 if claimed else PROJECTOR_IDLE_POLL_SECONDS)
        except asyncio.CancelledError:
            raise
        except Exception:
            logger.exception("Search-v2 projector tick failed")
            await asyncio.sleep(1.0)


async def _run_forever(projector: SearchV2Projector, *, worker_count: int = PROJECTOR_WORKERS) -> None:
    await asyncio.gather(*(_run_worker(projector) for _ in range(max(1, worker_count))))


def start_search_v2_projector() -> bool:
    global _task
    if _task is not None and not _task.done():
        return True
    from zerg.services.catalogd_supervisor import get_catalogd_projector_client

    catalog = get_catalogd_projector_client()
    search = get_searchd_projector_client()
    if catalog is None or search is None:
        return False
    projector = SearchV2Projector(
        catalog=catalog,
        search=search,
        render_workers=get_render_object_worker_pool(),
        import_gate=HistoryImportGate(catalog, label="Search projection", max_yield_seconds=DERIVED_MAX_YIELD_SECONDS),
    )
    _task = asyncio.create_task(_run_forever(projector), name="search-v2-projector")
    return True


async def stop_search_v2_projector() -> None:
    global _task
    if _task is not None:
        _task.cancel()
        try:
            await _task
        except asyncio.CancelledError:
            pass
    _task = None


__all__ = ["SearchV2Projector", "start_search_v2_projector", "stop_search_v2_projector"]
