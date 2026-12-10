"""CatalogDaemon RPC handlers for storage v2 raw/render/media, titles, migration, and projectors."""

from __future__ import annotations

import asyncio
import json
import logging
import time
from datetime import UTC
from datetime import datetime
from typing import Any

from zerg.catalogd.handlers._base import CatalogDaemonError
from zerg.catalogd.handlers._base import CatalogWriterBusy
from zerg.catalogd.handlers._base import _DaemonHandlerBase
from zerg.catalogd.handlers.validators import _STORAGE_PROVIDER_RE
from zerg.catalogd.handlers.validators import _canonical_uuid
from zerg.catalogd.handlers.validators import _input_link_candidates
from zerg.catalogd.handlers.validators import _is_canonical_uuid
from zerg.catalogd.handlers.validators import _is_hash
from zerg.catalogd.handlers.validators import _is_string
from zerg.catalogd.handlers.validators import _parse_datetime
from zerg.catalogd.handlers.validators import _partition_provider_facts
from zerg.catalogd.handlers.validators import _projector_name
from zerg.catalogd.handlers.validators import _revision
from zerg.catalogd.handlers.validators import _user_turns_json
from zerg.catalogd.handlers.validators import _validate_hash_batch
from zerg.catalogd.handlers.validators import _validate_media_commit
from zerg.catalogd.handlers.validators import _validate_projector_identity
from zerg.catalogd.handlers.validators import _validate_raw_object_commit
from zerg.catalogd.handlers.validators import _validate_render_order_key
from zerg.catalogd.handlers.validators import _validate_storage_identity_fields
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.store import SOURCE_RESUME_MAX_SOURCES
from zerg.catalogd.store import STORAGE_SESSION_READ_SCOPES
from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import HISTORY
from zerg.catalogd.writer_lanes import PRIMARY
from zerg.storage_v2.fields import bounded_text
from zerg.storage_v2.fields import canonical_text
from zerg.storage_v2.render_objects import SEMANTIC_PROJECTION_VERSION
from zerg.storage_v2.render_objects import TITLE_SOURCE_MAX_BYTES

TITLE_HEALTH_CACHE_SECONDS = 120.0
RENDER_OBJECT_ID_PAGE_LIMIT = 20_000
RENDER_OBJECT_READ_LIMIT = 1_000
logger = logging.getLogger(__name__)


class StorageProjectorsHandlersMixin(_DaemonHandlerBase):
    async def _open_source_epoch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            _validate_storage_identity_fields(params)
            params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
            predecessor = params["predecessor_source_epoch"]
            params["predecessor_source_epoch"] = (
                _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
            )
            params["opened_at"] = _parse_datetime(params["opened_at"], "opened_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.open_source_epoch, **params)
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source epoch identity or replacement boundary conflicts with catalog state",
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_raw_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {
            "protocol_version",
            "tenant_id",
            "owner_id",
            "session_id",
            "machine_id",
            "provider",
            "opaque_source_id",
            "source_epoch",
            "predecessor_source_epoch",
            "epoch_opened_at",
            "range_kind",
            "range_start",
            "range_end",
            "record_hashes",
            "envelope_id",
            "object_hash",
            "payload_hash",
            "compressed_hash",
            "object_path",
            "uncompressed_size",
            "compressed_size",
            "provenance_kind",
            "render_state",
            "media_refs",
            "projectors",
            "render_manifest",
            "session_facts",
            "sealed_at",
        }
        # Optional so pre-rotation callers (legacy replay, direct commits) stay
        # valid; absent means the envelope carried no conversation_reset records
        # and no provider facts. `input_link_candidates` asks the commit to link
        # delivered sends to this envelope's user events in the same
        # transaction, instead of a second writer round trip after it.
        # `ingest_lane` is "repair" for a machine's backfill and "live" otherwise;
        # it only picks the writer lane and never reaches the store.
        optional = {"conversation_resets", "provider_facts", "input_link_candidates", "ingest_lane"}
        provided = set(request.params)
        if provided - expected - optional or expected - provided:
            return self._error(request, "invalid_request", "storage.raw_object.commit.v2 has invalid parameters")
        params = dict(request.params)
        writer_lane = HISTORY if params.pop("ingest_lane", "live") == "repair" else PRIMARY
        params.setdefault("conversation_resets", [])
        params.setdefault("provider_facts", [])
        try:
            _validate_raw_object_commit(params)
            if "input_link_candidates" in params:
                params["input_link_candidates"] = tuple(_input_link_candidates(params["input_link_candidates"]))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        params["provider_facts"], dropped_facts = _partition_provider_facts(
            params["provider_facts"], range_start=params["range_start"], range_end=params["range_end"]
        )
        if dropped_facts:
            logger.warning(
                "storage.raw_object.commit.v2 dropped %d malformed provider fact(s) for session %s: %s",
                len(dropped_facts),
                params.get("session_id"),
                "; ".join(dropped_facts[:5]),
            )
        assert self._store is not None
        result = await self._run_store(self._store.commit_raw_object, lane=writer_lane, **params)
        if isinstance(result, dict):
            result["provider_facts_dropped"] = len(dropped_facts)
        if result.get("identity_mismatch") is True:
            return self._error(request, "invalid_request", "envelope_id does not match the frozen v2 identity")
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion tombstone",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        if result.get("source_epoch_missing") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source epoch is not registered",
                details={"reason": "source_epoch_missing"},
            )
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source range overlaps or conflicts with the registered epoch",
                details=result.get("conflict_details") or {},
            )
        if result.get("media_unavailable") is True:
            return self._error(
                request,
                "media_unavailable",
                "available media bytes must be durable before their transcript envelope",
                details={"media_hashes": result.get("media_hashes", [])},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_source_epoch_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            source_epoch = _canonical_uuid(request.params["source_epoch"], "source_epoch")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_position = request.params["after_position"]
        limit = request.params["limit"]
        if after_position is not None and (type(after_position) is not int or not 0 <= after_position < 1 << 64):
            return self._error(request, "invalid_request", "after_position must be a non-negative integer or null")
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # This manifest is recovery/control evidence used to reconcile a
        # retained local source after an ingest conflict. It must remain
        # available while timeline/detail traffic occupies the interactive
        # readers, otherwise the shipper cannot make the source healthy again.
        result = await self._run_control_read_store(
            self._store.read_source_epoch_manifest,
            source_epoch=source_epoch,
            after_position=after_position,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_source_resume(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            tenant_id = canonical_text(request.params["tenant_id"], field="tenant_id", maximum_bytes=255)
            machine_id = canonical_text(request.params["machine_id"], field="machine_id", maximum_bytes=255)
            raw_sources = request.params["sources"]
            if not isinstance(raw_sources, list) or not 1 <= len(raw_sources) <= SOURCE_RESUME_MAX_SOURCES:
                raise ValueError(f"sources must be a list of 1 to {SOURCE_RESUME_MAX_SOURCES} items")
            sources = []
            for item in raw_sources:
                if not isinstance(item, dict) or set(item) != {"provider", "opaque_source_id", "range_kind"}:
                    raise ValueError("each source needs provider, opaque_source_id and range_kind")
                provider = item["provider"]
                if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
                    raise ValueError("provider must be canonical lowercase ASCII")
                if item["range_kind"] not in {"byte_offset", "record_ordinal"}:
                    raise ValueError("range_kind must be byte_offset or record_ordinal")
                sources.append(
                    {
                        "provider": provider,
                        "opaque_source_id": canonical_text(item["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096),
                        "range_kind": item["range_kind"],
                    }
                )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Recovery/control evidence for a machine that lost its state: it must stay
        # answerable while interactive readers are saturated.
        result = await self._run_control_read_store(
            self._store.read_source_resume,
            tenant_id=tenant_id,
            machine_id=machine_id,
            sources=sources,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _precheck_source_epoch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            params["tenant_id"] = canonical_text(params["tenant_id"], field="tenant_id", maximum_bytes=255)
            params["machine_id"] = canonical_text(params["machine_id"], field="machine_id", maximum_bytes=255)
            params["opaque_source_id"] = canonical_text(params["opaque_source_id"], field="opaque_source_id", maximum_bytes=4_096)
            provider = params["provider"]
            if not isinstance(provider, str) or _STORAGE_PROVIDER_RE.fullmatch(provider) is None:
                raise ValueError("provider must be canonical lowercase ASCII")
            params["session_id"] = _canonical_uuid(params["session_id"], "session_id")
            params["source_epoch"] = _canonical_uuid(params["source_epoch"], "source_epoch")
            predecessor = params["predecessor_source_epoch"]
            params["predecessor_source_epoch"] = (
                _canonical_uuid(predecessor, "predecessor_source_epoch") if predecessor is not None else None
            )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Control read lane: a refused envelope must stay cheap even while timeline readers are saturated.
        result = await self._run_control_read_store(self._store.precheck_source_epoch_admission, **params)
        if result.get("source_epoch_conflict") is True:
            return self._error(
                request,
                "source_epoch_conflict",
                "source range overlaps or conflicts with the registered epoch",
                details=result.get("conflict_details") or {},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _raw_objects_exist_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            envelope_ids = _validate_hash_batch(request.params["envelope_ids"], field="envelope_ids")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.raw_objects_exist_batch, envelope_ids=envelope_ids)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_id"}, {"session_id", "scope"}):
            return self._error(request, "invalid_request", "storage.session.read.v2 requires session_id")
        scope = request.params.get("scope", "page")
        if scope not in STORAGE_SESSION_READ_SCOPES:
            return self._error(request, "invalid_request", "scope must be page, header or session")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Session detail is a read snapshot and must not queue behind claims or ingest commits.
        result = await self._coalesced_session_detail_read(
            "storage.session.read.v2",
            self._store.read_storage_session,
            session_id=session_id,
            scope=scope,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_for_projector(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # The projector reads the session row and its revision, never provenance.
        result = await self._run_projector_read_store(self._store.read_storage_session, session_id=session_id, scope="session")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _lookup_storage_canary_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        max_age_seconds = request.params["max_age_seconds"]
        if type(max_age_seconds) is not int or not 1 <= max_age_seconds <= 3_600:
            return self._error(
                request,
                "invalid_request",
                "max_age_seconds must be an integer from 1 through 3600",
            )
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.lookup_storage_canary_session,
            observed_at=observed_at,
            max_age_seconds=max_age_seconds,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_title_candidates(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"limit"} or type(request.params["limit"]) is not int or not 1 <= request.params["limit"] <= 100:
            return self._error(request, "invalid_request", "title candidates require limit from 1 through 100")
        assert self._store is not None
        # Title generation is background projection work, not an interactive
        # catalog consumer. Large candidate scans must not occupy both user
        # read slots while the timeline is loading.
        result = await self._run_projector_read_store(
            self._store.list_storage_title_candidates,
            limit=request.params["limit"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _complete_storage_title(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) - {"source"} != {"session_id", "title", "completed_at"}:
            return self._error(request, "invalid_request", "title completion has invalid parameters")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            title = bounded_text(request.params["title"], "title", 255)
            completed_at = _parse_datetime(request.params["completed_at"], "completed_at")
            source = request.params.get("source", "ai")
            if source not in {"ai", "provider", "user"}:
                raise ValueError("title source must be ai, provider, or user")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.complete_storage_title, session_id=session_id, title=title, completed_at=completed_at, source=source
        )
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_storage_title(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            reason = bounded_text(request.params["reason"], "reason", 128)
            failed_at = _parse_datetime(request.params["failed_at"], "failed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.fail_storage_title, session_id=session_id, reason=reason, failed_at=failed_at)
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    def _storage_title_dependency_identity(self, params: dict) -> dict:
        return {
            "provider": bounded_text(params["provider"], "provider", 64),
            "model": bounded_text(params["model"], "model", 255),
            "credential_binding": bounded_text(params["credential_binding"], "credential_binding", 128),
            "credential_generation": bounded_text(params["credential_generation"], "credential_generation", 64),
        }

    async def _reconcile_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_storage_title_dependency, **params)
        self._title_health_cache = None
        return CatalogRpcResponse(id=request.id, result=result)

    async def _acquire_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["session_id"] = _canonical_uuid(request.params["session_id"], "session_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
            lease_seconds = request.params["lease_seconds"]
            if type(lease_seconds) is not int or not 10 <= lease_seconds <= 300:
                raise ValueError("lease_seconds must be an integer from 10 through 300")
            params["lease_seconds"] = lease_seconds
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.acquire_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing") or result.get("session_missing"):
            return self._error(request, "not_found", "title dependency or session does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["session_id"] = _canonical_uuid(request.params["session_id"], "session_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            failure_class = bounded_text(request.params["failure_class"], "failure_class", 64)
            if failure_class not in {"authentication", "availability"}:
                raise ValueError("failure_class must be authentication or availability")
            params["failure_class"] = failure_class
            params["reason"] = bounded_text(request.params["reason"], "reason", 255)
            params["failed_at"] = _parse_datetime(request.params["failed_at"], "failed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.fail_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing"):
            return self._error(request, "not_found", "title dependency does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _recover_storage_title_dependency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = self._storage_title_dependency_identity(request.params)
            params["incident_id"] = _canonical_uuid(request.params["incident_id"], "incident_id")
            params["probe_token"] = _canonical_uuid(request.params["probe_token"], "probe_token")
            params["recovered_at"] = _parse_datetime(request.params["recovered_at"], "recovered_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.recover_storage_title_dependency, **params)
        self._title_health_cache = None
        if result.get("dependency_missing"):
            return self._error(request, "not_found", "title dependency does not exist")
        if result.get("claim_conflict"):
            return self._error(request, "conflict", "title dependency recovery does not own the active probe")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_title_dependency_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        now = time.monotonic()
        cached = self._title_health_cache
        if cached is not None and now - cached[0] < TITLE_HEALTH_CACHE_SECONDS:
            return CatalogRpcResponse(id=request.id, result=cached[1])
        # This is an operator-wide scan over the full session catalog. During
        # a backfill, dependency mutations invalidate the short cache often;
        # keep those repeated health scans off the two queue-free user slots.
        result = await self._run_projector_read_store(self._store.read_storage_title_dependency_health)
        self._title_health_cache = (now, result)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_churn_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_storage_churn_health)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_unserved_render_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_unserved_render_health)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _delete_storage_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            deletion_id = _canonical_uuid(request.params["deletion_id"], "deletion_id")
            reason_value = request.params["reason"]
            reason = bounded_text(reason_value, "reason", 64) if reason_value is not None else None
            deleted_at = _parse_datetime(request.params["deleted_at"], "deleted_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.delete_storage_session,
            session_id=session_id,
            deletion_id=deletion_id,
            reason=reason,
            deleted_at=deleted_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _retire_legacy_twin_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            twin_session_id = _canonical_uuid(request.params["twin_session_id"], "twin_session_id")
            window_seconds = request.params["window_seconds"]
            if type(window_seconds) is not int or not 1 <= window_seconds <= 600:
                raise ValueError("window_seconds must be an integer from 1 to 600")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.retire_legacy_twin_session,
            session_id=session_id,
            twin_session_id=twin_session_id,
            window_seconds=window_seconds,
            observed_at=observed_at,
        )
        if result.get("session_missing"):
            return self._error(request, "not_found", "storage session does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "session does not satisfy the legacy twin proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_relinked_legacy_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.reconcile_relinked_legacy_session,
            session_id=session_id,
            observed_at=observed_at,
        )
        if result.get("session_missing"):
            return self._error(request, "not_found", "storage session does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "session does not satisfy relinked legacy duplicate proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reclaim_retired_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not isinstance(params["retired_before"], str):
            return self._error(request, "invalid_request", "retired_before must be an ISO-8601 timestamp")
        try:
            retired_before = _parse_datetime(params["retired_before"], "retired_before")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        limit = params["limit"]
        after_revision = params["after_revision"]
        after_rowid = params["after_rowid"]
        if type(limit) is not int or not 1 <= limit <= 5000:
            return self._error(request, "invalid_request", "limit must be an integer between 1 and 5000")
        if (after_revision is None) != (after_rowid is None):
            return self._error(request, "invalid_cursor", "after_revision and after_rowid must both be null or both be set")
        try:
            parsed_revision = None if after_revision is None else int(after_revision)
            parsed_rowid = None if after_rowid is None else int(after_rowid)
        except (TypeError, ValueError):
            return self._error(request, "invalid_cursor", "after_revision and after_rowid must be integers")
        assert self._store is not None
        # Plan on the read lane, delete on the derived lane: live writes
        # (heartbeats, runtime events, ingest) go first, and the writer is held
        # only for the delete. On the primary lane a page held the writer for
        # up to 32.6 s on david010 (2026-12-10) and runtime event batches got 503s.
        plan = await self._run_read_store(
            self._store.plan_retired_render_reclaim,
            retired_before=retired_before,
            limit=limit,
            after_revision=parsed_revision,
            after_rowid=parsed_rowid,
        )
        deleted = {"deleted_rows": 0, "kept_on_recheck": 0, "objects": []}
        if plan["candidates"]:
            deleted = await self._run_derived_write_waiting(
                self._store.delete_retired_render_candidates,
                object_ids=tuple(plan["candidates"]),
                retired_before=retired_before,
            )
        result = {key: value for key, value in plan.items() if key != "candidates"}
        result.update(deleted)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _plan_retired_raw_reclaim(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not isinstance(params["retired_before"], str):
            return self._error(request, "invalid_request", "retired_before must be an ISO-8601 timestamp")
        try:
            retired_before = _parse_datetime(params["retired_before"], "retired_before")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        max_objects = params["max_objects"]
        if type(max_objects) is not int or not 1 <= max_objects <= 50_000:
            return self._error(request, "invalid_request", "max_objects must be an integer between 1 and 50000")
        after_source = params["after_source"]
        if after_source is not None and (
            not isinstance(after_source, list) or len(after_source) != 3 or not all(isinstance(part, str) for part in after_source)
        ):
            return self._error(request, "invalid_cursor", "after_source must be null or [machine_id, provider, opaque_source_id]")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.plan_retired_raw_reclaim,
            retired_before=retired_before,
            after_source=tuple(after_source) if after_source is not None else None,
            max_objects=max_objects,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _mark_raw_objects_reclaimed(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not isinstance(params["retired_before"], str):
            return self._error(request, "invalid_request", "retired_before must be an ISO-8601 timestamp")
        try:
            retired_before = _parse_datetime(params["retired_before"], "retired_before")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        envelope_ids = params["envelope_ids"]
        proof_envelope_ids = params["proof_envelope_ids"]
        for name, value in (("envelope_ids", envelope_ids), ("proof_envelope_ids", proof_envelope_ids)):
            if (
                not isinstance(value, list)
                or len(value) > 50_000
                or not all(isinstance(item, str) and 0 < len(item) <= 64 for item in value)
            ):
                return self._error(request, "invalid_request", f"{name} must be a list of at most 50000 envelope ids")
        assert self._store is not None
        result = await self._run_derived_write_waiting(
            self._store.mark_raw_objects_reclaimed,
            envelope_ids=tuple(envelope_ids),
            proof_envelope_ids=tuple(proof_envelope_ids),
            retired_before=retired_before,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _run_derived_write_waiting(self, operation: Any, **kwargs: Any) -> Any:
        """A derived-lane write that waits out a full queue for a few seconds instead of failing at once."""

        for _attempt in range(100):
            try:
                return await self._run_store(operation, lane=DERIVED, **kwargs)
            except CatalogWriterBusy:
                await asyncio.sleep(0.1)
        return await self._run_store(operation, lane=DERIVED, **kwargs)

    async def _render_objects_known_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            object_hashes = _validate_hash_batch(request.params["object_hashes"], field="object_hashes")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.render_objects_known_batch, object_hashes=object_hashes)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _restore_storage_render_generation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.restore_storage_render_generation,
            session_id=session_id,
            generation_id=generation_id,
            observed_at=observed_at,
        )
        if result.get("session_missing") or result.get("generation_missing"):
            return self._error(request, "not_found", "storage session or render generation does not exist")
        if result.get("proof_conflict"):
            return self._error(
                request,
                "conflict",
                "render generation does not satisfy restore proof",
                details={"reason": result["proof_conflict"]},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        before_time = request.params["before_last_activity_at"]
        before_id = request.params["before_session_id"]
        if (before_time is None) != (before_id is None):
            return self._error(request, "invalid_cursor", "timeline cursor fields must both be null or both be set")
        try:
            parsed_time = _parse_datetime(before_time, "before_last_activity_at") if before_time is not None else None
            parsed_id = _canonical_uuid(before_id, "before_session_id") if before_id is not None else None
        except ValueError as exc:
            return self._error(request, "invalid_cursor", str(exc))
        filters: dict[str, str | None] = {}
        for field, maximum in (("project", 255), ("provider", 32)):
            value = request.params[field]
            if value is not None and not _is_string(value, maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must be null or a bounded non-empty string")
            filters[field] = value
        include_test = request.params["include_test"]
        limit = request.params["limit"]
        if type(include_test) is not bool or type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "include_test/limit are invalid")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_storage_sessions,
            owner_id=owner_id,
            before_last_activity_at=parsed_time,
            before_session_id=parsed_id,
            project=filters["project"],
            provider=filters["provider"],
            include_test=include_test,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"owner_id"} or not _is_string(request.params["owner_id"], maximum=64):
            return self._error(request, "invalid_request", "storage.health.v2 requires owner_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_storage_health,
            owner_id=request.params["owner_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_tenant_funnel_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params.get("owner_id")
        if set(request.params) != {"owner_id"} or not _is_string(owner_id, maximum=18) or not (owner_id.isascii() and owner_id.isdigit()):
            return self._error(request, "invalid_request", "tenant.funnel.facts.read.v2 requires a numeric owner_id")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_tenant_funnel_facts, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_telemetry_summary(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_storage_telemetry_summary)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_raw_manifest(
        self,
        request: CatalogRpcRequest,
        *,
        projector: bool = False,
    ) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        after_source_key = request.params["after_source_key"]
        if after_source_key is not None:
            try:
                decoded_key = json.loads(after_source_key)
            except (TypeError, json.JSONDecodeError):
                return self._error(request, "invalid_cursor", "after_source_key must be canonical JSON or null")
            if (
                not isinstance(decoded_key, list)
                or len(decoded_key) != 6
                or any(not isinstance(value, str) or not value for value in decoded_key)
                or not _is_canonical_uuid(decoded_key[3])
                or len(decoded_key[4]) != 20
                or not decoded_key[4].isdecimal()
                or not _is_hash(decoded_key[5])
            ):
                return self._error(request, "invalid_cursor", "after_source_key is invalid")
            canonical = json.dumps(decoded_key, separators=(",", ":"))
            if canonical != after_source_key:
                return self._error(request, "invalid_cursor", "after_source_key is not canonical")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        if projector:
            result = await self._run_projector_read_store(
                self._store.read_storage_session_raw_manifest,
                session_id=session_id,
                owner_id=owner_id,
                after_source_key=after_source_key,
                limit=limit,
            )
        else:
            result = await self._coalesced_session_detail_read(
                "storage.session.raw_manifest.v2",
                self._store.read_storage_session_raw_manifest,
                session_id=session_id,
                owner_id=owner_id,
                after_source_key=after_source_key,
                limit=limit,
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_raw_neighborhood(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        envelope_id = request.params["envelope_id"]
        if not _is_hash(envelope_id):
            return self._error(request, "invalid_request", "envelope_id must be lowercase SHA-256 hex")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.raw_neighborhood.v2",
            self._store.read_storage_session_raw_neighborhood,
            session_id=session_id,
            owner_id=owner_id,
            envelope_id=envelope_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_turn_index(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.turn_index.v2",
            self._store.read_storage_session_turn_index,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_render_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"session_id", "owner_id", "generation_id", "anchor", "after_order_key", "before_order_key", "limit"}
        if not required <= set(request.params) <= required | {"object_cursor"}:
            return self._error(request, "invalid_request", "storage.session.render_manifest.v2 has invalid parameters")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        anchor = request.params["anchor"]
        if anchor not in {"start", "tail"}:
            return self._error(request, "invalid_request", "anchor must be start or tail")
        after_order_key = request.params["after_order_key"]
        before_order_key = request.params["before_order_key"]
        if after_order_key is not None and before_order_key is not None:
            return self._error(request, "invalid_request", "only one render cursor direction may be set")
        if after_order_key is not None:
            try:
                _validate_render_order_key(after_order_key, "after_order_key")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        if before_order_key is not None:
            try:
                _validate_render_order_key(before_order_key, "before_order_key")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        object_cursor = request.params.get("object_cursor")
        if object_cursor is not None:
            try:
                decoded_cursor = json.loads(object_cursor) if isinstance(object_cursor, str) else None
            except json.JSONDecodeError:
                decoded_cursor = None
            if not isinstance(decoded_cursor, list) or len(decoded_cursor) != 8 or not _is_string(decoded_cursor[7], maximum=64):
                return self._error(request, "invalid_request", "object_cursor must be an order key followed by an object_id")
            try:
                _validate_render_order_key(json.dumps(decoded_cursor[:7]), "object_cursor")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "storage.session.render_manifest.v2",
            self._store.read_storage_session_render_manifest,
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            anchor=anchor,
            after_order_key=after_order_key,
            before_order_key=before_order_key,
            limit=limit,
            object_cursor=object_cursor,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_session_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_object_id = request.params["after_object_id"]
        if after_object_id is not None and not _is_hash(after_object_id):
            return self._error(request, "invalid_request", "after_object_id must be lowercase SHA-256 hex or null")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # Search and embedding projectors can spend seconds reconstructing a
        # large render snapshot. Keep those background reads off the bounded
        # interactive pool so timeline/auth/machine reads retain admission
        # capacity while a corpus backfill is active.
        result = await self._run_projector_read_store(
            self._store.list_storage_session_render_objects,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            after_object_id=after_object_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_storage_session_render_object_ids(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = (
                _canonical_uuid(request.params["generation_id"], "generation_id") if request.params["generation_id"] is not None else None
            )
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_object_id = request.params["after_object_id"]
        if after_object_id is not None and not _is_hash(after_object_id):
            return self._error(request, "invalid_request", "after_object_id must be lowercase SHA-256 hex or null")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= RENDER_OBJECT_ID_PAGE_LIMIT:
            return self._error(request, "invalid_request", f"limit must be an integer from 1 through {RENDER_OBJECT_ID_PAGE_LIMIT}")
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.list_storage_session_render_object_ids,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            after_object_id=after_object_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_storage_session_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            snapshot_revision = _revision(request.params["snapshot_revision"], "snapshot_revision")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        object_ids = request.params["object_ids"]
        if (
            not isinstance(object_ids, list)
            or not 1 <= len(object_ids) <= RENDER_OBJECT_READ_LIMIT
            or not all(_is_hash(object_id) for object_id in object_ids)
        ):
            return self._error(
                request,
                "invalid_request",
                f"object_ids must be 1 through {RENDER_OBJECT_READ_LIMIT} lowercase SHA-256 hashes",
            )
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.read_storage_session_render_objects,
            session_id=session_id,
            generation_id=generation_id,
            snapshot_revision=snapshot_revision,
            object_ids=object_ids,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session_purge_manifest(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        after_kind = request.params["after_kind"]
        after_key = request.params["after_key"]
        if after_kind is not None and after_kind not in ("media", "raw", "render"):
            return self._error(request, "invalid_cursor", "after_kind must be media, raw, render, or null")
        if (after_kind is None) != (after_key is None):
            return self._error(request, "invalid_cursor", "after_kind and after_key must be given together")
        if after_key is not None and not _is_string(after_key, maximum=255):
            return self._error(request, "invalid_cursor", "after_key must be a bounded non-empty string")
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        # A whole-corpus deletion pages this in the background; keep it off the
        # bounded interactive pool so timeline reads keep their admission.
        result = await self._run_projector_read_store(
            self._store.read_session_purge_manifest,
            session_id=session_id,
            after_kind=after_kind,
            after_key=after_key,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_owned_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if not _is_string(owner_id, maximum=64):
            return self._error(request, "invalid_request", "owner_id must be a bounded non-empty string")
        after_session_id = request.params["after_session_id"]
        if after_session_id is not None:
            try:
                after_session_id = str(_canonical_uuid(after_session_id, "after_session_id"))
            except ValueError as exc:
                return self._error(request, "invalid_cursor", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.list_owned_sessions,
            owner_id=owner_id,
            after_session_id=after_session_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_storage_semantic_projection(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id")
            generation_id = _canonical_uuid(request.params["generation_id"], "generation_id")
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
            raw_objects = request.params["objects"]
            if not isinstance(raw_objects, list) or not 0 <= len(raw_objects) <= 1_000:
                raise ValueError("objects must contain 0 through 1000 rows")
            objects: list[dict[str, object]] = []
            for item in raw_objects:
                if not isinstance(item, dict):
                    raise ValueError("semantic repair object must be an object")
                object_expected = {
                    "object_id",
                    "event_count",
                    "user_messages",
                    "assistant_messages",
                    "tool_calls",
                    "abandoned_events",
                    "first_user_message_preview",
                    "last_visible_text_preview",
                }
                count_fields = {"object_id", "event_count", "abandoned_events"}
                optional_fields = {"user_turns", "semantic_projection_version", "first_user_message_title_source"}
                if set(item) != count_fields and set(item) - optional_fields != object_expected:
                    raise ValueError("semantic repair object has invalid fields")
                version = item.get("semantic_projection_version", 1)
                if type(version) is not int or not 1 <= version <= SEMANTIC_PROJECTION_VERSION:
                    raise ValueError("semantic repair semantic_projection_version is invalid")
                if not _is_hash(item["object_id"]):
                    raise ValueError("semantic repair object_id must be lowercase SHA-256 hex")
                for field in item.keys() & {"event_count", "user_messages", "assistant_messages", "tool_calls", "abandoned_events"}:
                    value = item[field]
                    if type(value) is not int or not 0 <= value <= 10_000:
                        raise ValueError(f"semantic repair {field} exceeds its bound")
                if item["abandoned_events"] > item["event_count"]:
                    raise ValueError("semantic repair abandoned_events exceeds event_count")
                for field in item.keys() & {"first_user_message_preview", "last_visible_text_preview"}:
                    value = item[field]
                    if value is not None:
                        item[field] = bounded_text(value, f"semantic repair {field}", 2_000)
                if item.get("first_user_message_title_source") is not None:
                    item["first_user_message_title_source"] = bounded_text(
                        item["first_user_message_title_source"],
                        "semantic repair first_user_message_title_source",
                        TITLE_SOURCE_MAX_BYTES,
                    )
                if "user_turns" in item:
                    item["user_turns"] = _user_turns_json(item["user_turns"], item["user_messages"], "semantic repair")
                objects.append(dict(item))
            if len({str(item["object_id"]) for item in objects}) != len(objects):
                raise ValueError("semantic repair objects must be unique")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.repair_storage_semantic_projection,
            session_id=session_id,
            owner_id=owner_id,
            generation_id=generation_id,
            objects=tuple(objects),
            observed_at=observed_at,
        )
        if result.get("session_deleted"):
            return self._error(request, "session_deleted", "session has a durable deletion fence")
        if result.get("not_found"):
            return self._error(request, "not_found", "session or current render generation was not found")
        if result.get("conflict"):
            return self._error(request, "conflict", "semantic repair does not match the current render generation")
        if result.get("invalid_request"):
            return self._error(request, "invalid_request", "semantic repair request is invalid")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_media_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {"media_hash", "state", "mime_type", "byte_size", "object_path", "session_refs", "observed_at"}
        # `thumb_hash` is optional: an older engine simply has no preview to
        # report, and a non-image object never has one.
        if set(request.params) - {"thumb_hash", "derived_from", "width", "height"} != expected:
            return self._error(request, "invalid_request", "storage.media.commit.v2 has invalid parameters")
        params = dict(request.params)
        try:
            _validate_media_commit(params)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.commit_media_object, **params)
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion fence",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        if result.get("manifest_conflict") is True:
            return self._error(request, "conflict", "media manifest conflicts with catalog state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_media_object(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        media_hash = request.params["media_hash"]
        if not _is_hash(media_hash):
            return self._error(request, "invalid_request", "media_hash must be lowercase SHA-256 hex")
        try:
            session_id = _canonical_uuid(request.params["session_id"], "session_id") if request.params["session_id"] is not None else None
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_media_object,
            media_hash=media_hash,
            session_id=session_id,
            owner_id=owner_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _media_objects_exist_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            media_hashes = _validate_hash_batch(request.params["media_hashes"], field="media_hashes")
            owner_id = bounded_text(request.params["owner_id"], "owner_id", 64)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.media_objects_exist_batch,
            media_hashes=media_hashes,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_migration_run(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            run_id = _canonical_uuid(request.params["run_id"], "run_id")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.summarize_legacy_migration_run, run_id=run_id)
        if result.get("run_missing"):
            return self._error(request, "not_found", "migration run does not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _advance_projector_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["desired_revision"] = _revision(request.params["desired_revision"], "desired_revision")
            params["observed_at"] = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.advance_projector_state, **params)
        if result.get("session_deleted") is True:
            return self._error(
                request,
                "session_deleted",
                "session has a durable deletion fence",
                details={"deletion_revision": result.get("deletion_revision")},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _claim_projector_lag(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        try:
            params["projector"] = _projector_name(params["projector"])
            params["worker_id"] = bounded_text(params["worker_id"], "worker_id", 255)
            params["claim_token"] = str(_canonical_uuid(params["claim_token"], "claim_token"))
            params["now"] = _parse_datetime(params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if type(params["lease_seconds"]) is not int or not 1 <= params["lease_seconds"] <= 3_600:
            return self._error(request, "invalid_request", "lease_seconds must be an integer from 1 through 3600")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        result = await self._run_store(self._store.claim_projector_lag, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector claim token conflicts with catalog state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _complete_projector_claim(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["claim_token"] = str(_canonical_uuid(request.params["claim_token"], "claim_token"))
            params["completed_revision"] = _revision(request.params["completed_revision"], "completed_revision")
            params["completed_at"] = _parse_datetime(request.params["completed_at"], "completed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.complete_projector_claim, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector completion does not match the active claim")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _fail_projector_claim(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            params = _validate_projector_identity(request.params)
            params["claim_token"] = str(_canonical_uuid(request.params["claim_token"], "claim_token"))
            params["error_code"] = bounded_text(request.params["error_code"], "error_code", 64)
            error_message = request.params["error_message"]
            params["error_message"] = bounded_text(error_message, "error_message", 2_048) if error_message is not None else None
            params["failed_at"] = _parse_datetime(request.params["failed_at"], "failed_at")
            params["retry_at"] = _parse_datetime(request.params["retry_at"], "retry_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if params["retry_at"] < params["failed_at"]:
            return self._error(request, "invalid_request", "retry_at must not precede failed_at")
        assert self._store is not None
        result = await self._run_store(self._store.fail_projector_claim, lane=DERIVED, **params)
        if result.get("claim_conflict") is True:
            return self._error(request, "conflict", "projector failure does not match the active claim")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_projector_lag(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            after = request.params["after_session_id"]
            after_session_id = str(_canonical_uuid(after, "after_session_id")) if after is not None else None
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_projector_lag,
            projector=projector,
            after_session_id=after_session_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_projector_coverage(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_projector_coverage,
            projector=projector,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _requeue_projector_states(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            raw_session_ids = request.params["session_ids"]
            if not isinstance(raw_session_ids, list) or not 1 <= len(raw_session_ids) <= 100:
                raise ValueError("session_ids must contain from 1 through 100 UUIDs")
            session_ids = [_canonical_uuid(value, "session_ids") for value in raw_session_ids]
            if len(set(session_ids)) != len(session_ids):
                raise ValueError("session_ids must be unique")
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.requeue_projector_states,
            projector=projector,
            session_ids=session_ids,
            observed_at=observed_at,
        )
        if result.get("missing_session_ids"):
            return self._error(request, "not_found", "one or more projector states do not exist")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _bind_projector_store(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            projector = _projector_name(request.params["projector"])
            store_id = _canonical_uuid(request.params["store_id"], "store_id")
            schema_generation = bounded_text(
                request.params["schema_generation"],
                "schema_generation",
                128,
            )
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.bind_projector_store,
            projector=projector,
            store_id=store_id,
            schema_generation=schema_generation,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    def _record_deployment_activation(self, *, image_digest: str, generation: str) -> dict[str, Any]:
        if self._engine is None:
            raise CatalogDaemonError("catalog engine is not ready")
        now = datetime.now(UTC).isoformat()
        with self._engine.begin() as connection:
            row = (
                connection.exec_driver_sql(
                    """
                SELECT deployment_activation_image_digest,
                       deployment_activation_generation,
                       deployment_activation_at
                  FROM catalog_meta
                 WHERE singleton = 1
                """
                )
                .mappings()
                .one_or_none()
            )
            if row is None:
                raise CatalogDaemonError("catalog activation metadata is missing")
            existing_digest = row["deployment_activation_image_digest"]
            existing_generation = row["deployment_activation_generation"]
            existing_at = row["deployment_activation_at"]
            if any(value is not None for value in (existing_digest, existing_generation, existing_at)):
                if not all(isinstance(value, str) and value.strip() for value in (existing_digest, existing_generation, existing_at)):
                    return {"conflict": "catalog activation evidence is malformed"}
                if existing_digest.strip() == image_digest and existing_generation.strip() == generation:
                    return {
                        "activation": {
                            "image_digest": existing_digest.strip(),
                            "generation": existing_generation.strip(),
                            "activated_at": existing_at,
                        }
                    }
            connection.exec_driver_sql(
                """
                UPDATE catalog_meta
                   SET deployment_activation_image_digest = ?,
                       deployment_activation_generation = ?,
                       deployment_activation_at = ?,
                       updated_at = ?
                 WHERE singleton = 1
                """,
                (image_digest, generation, now, now),
            )
        return {
            "activation": {
                "image_digest": image_digest,
                "generation": generation,
                "activated_at": now,
            }
        }
