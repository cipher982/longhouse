"""CatalogDaemon RPC handlers for queued inputs, receipts, attachments, render shadow, and provider facts."""

from __future__ import annotations

import logging
import uuid
from datetime import datetime

from zerg.catalogd.handlers._base import _DaemonHandlerBase
from zerg.catalogd.handlers.validators import _canonical_uuid
from zerg.catalogd.handlers.validators import _input_link_candidates
from zerg.catalogd.handlers.validators import _is_canonical_uuid
from zerg.catalogd.handlers.validators import _is_hash
from zerg.catalogd.handlers.validators import _is_string
from zerg.catalogd.handlers.validators import _parse_datetime
from zerg.catalogd.handlers.validators import _partition_provider_facts
from zerg.catalogd.handlers.validators import _validate_input_attachment
from zerg.catalogd.handlers.validators import _validate_input_receipt
from zerg.catalogd.handlers.validators import _validate_provider_facts
from zerg.catalogd.handlers.validators import _validate_render_manifest
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.store_mixins.render_shadow import REBUILD_INPUT_SECTIONS
from zerg.catalogd.store_mixins.transcript_chunks import MAX_TRANSCRIPT_CHUNK_PROBES
from zerg.catalogd.store_mixins.transcript_chunks import MAX_TRANSCRIPT_CHUNK_WINDOW
from zerg.catalogd.store_mixins.transcript_chunks import MAX_TRANSCRIPT_CHUNK_WRITE
from zerg.catalogd.store_mixins.transcript_chunks import TRANSCRIPT_CHUNK_FILTER_HEX
from zerg.catalogd.store_mixins.transcript_chunks import TRANSCRIPT_CHUNK_WRITE_FIELDS
from zerg.catalogd.writer_lanes import DERIVED
from zerg.catalogd.writer_lanes import INTERACTIVE
from zerg.storage_v2.fields import canonical_text

logger = logging.getLogger(__name__)


class InputsRenderHandlersMixin(_DaemonHandlerBase):
    async def _list_queued_input_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        # Recovery polling is background maintenance. Keep it off the scarce
        # interactive lane so a stuck recovery pass cannot reject user reads.
        result = await self._run_projector_read_store(self._store.list_queued_input_sessions, limit=limit)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _sweep_stale_delivering_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 500:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 500")
        assert self._store is not None
        result = await self._run_store(self._store.sweep_stale_delivering_inputs, limit=limit)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _claim_queued_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        delivery_request_id = request.params["delivery_request_id"]
        if not _is_string(delivery_request_id, maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.claim_queued_input,
            session_id=session_id,
            delivery_request_id=delivery_request_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session_input_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        session_id = request.params["session_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_session_activity,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_queued_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        receipt_id = request.params["receipt_id"]
        try:
            parsed = uuid.UUID(receipt_id) if isinstance(receipt_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != receipt_id:
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        delivery_request_id = request.params["delivery_request_id"]
        if not _is_string(delivery_request_id, maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        status = request.params["status"]
        # "queued" returns a claimed receipt to the queue after a transient
        # transport failure, so a disconnected machine makes delivery late
        # rather than losing the input.
        if status not in {"delivered", "failed", "queued"}:
            return self._error(request, "invalid_request", "status must be delivered, failed, or queued")
        error = request.params["error"]
        if error is not None and (not isinstance(error, str) or not error or len(error) > 500):
            return self._error(request, "invalid_request", "error must be null or contain 1 to 500 characters")
        # The transcript event the Machine Agent says a delivered send became.
        durable_event_id = request.params["durable_event_id"]
        if durable_event_id is not None and (status != "delivered" or not _is_string(durable_event_id, maximum=128)):
            return self._error(
                request, "invalid_request", "durable_event_id must be null or, for a delivered send, contain 1 to 128 characters"
            )
        assert self._store is not None
        result = await self._run_store(
            self._store.finish_queued_input,
            receipt_id=receipt_id,
            delivery_request_id=delivery_request_id,
            status=status,
            error=error,
            durable_event_id=durable_event_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            receipt = _validate_input_receipt(request.params["receipt"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_input_receipt, lane=INTERACTIVE, receipt=receipt)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_input_attachment(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        allow_unbound = request.params["allow_unbound"]
        if type(allow_unbound) is not bool:
            return self._error(request, "invalid_request", "allow_unbound must be a boolean")
        try:
            attachment = _validate_input_attachment(request.params["attachment"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.create_input_attachment,
            attachment=attachment,
            allow_unbound=allow_unbound,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _delete_input_attachments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_store(
            self._store.delete_input_attachments,
            owner_id=owner_id,
            session_id=request.params["session_id"],
            input_receipt_id=request.params["input_receipt_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_input_attachments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if type(request.params["owner_id"]) is not int or request.params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_input_attachments, **request.params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_input_attachment(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if type(request.params["owner_id"]) is not int or request.params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field in ("session_id", "input_receipt_id", "attachment_id"):
            if not _is_canonical_uuid(request.params[field]):
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_input_attachment, **request.params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        session_id = request.params["session_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        client_request_id = request.params["client_request_id"]
        if not _is_string(client_request_id, maximum=255):
            return self._error(request, "invalid_request", "client_request_id must contain 1 to 255 characters")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_input_receipt,
            owner_id=owner_id,
            session_id=session_id,
            client_request_id=client_request_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_recent_input_receipts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.recent.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_recent_input_receipts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_input_receipts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.receipts.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_input_receipts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _export_session_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 500:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 500")
        after = params["after"]
        if after is not None:
            if not (isinstance(after, list) and len(after) == 2 and all(_is_string(value, maximum=255) for value in after)):
                return self._error(request, "invalid_request", "after must be null or [created_at, id]")
            try:
                datetime.fromisoformat(after[0])
            except ValueError:
                return self._error(request, "invalid_request", "after[0] must be an ISO timestamp")
        assert self._store is not None
        result = await self._run_read_store(self._store.export_session_inputs, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_provider_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session_id"} or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.provider_facts.list.v2 requires a canonical session_id")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_provider_facts,
            session_id=request.params["session_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_render_rebuild_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.read_render_rebuild_inputs, session_id=request.params["session_id"])
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_render_rebuild_page(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if params["section"] not in REBUILD_INPUT_SECTIONS:
            return self._error(request, "invalid_request", f"section must be one of {', '.join(REBUILD_INPUT_SECTIONS)}")
        if type(params["limit"]) is not int or params["limit"] < 1:
            return self._error(request, "invalid_request", "limit must be a positive integer")
        if params["after"] is not None and not isinstance(params["after"], (str, int)):
            return self._error(request, "invalid_request", "after must be a cursor from the previous page or null")
        assert self._store is not None
        result = await self._run_projector_read_store(
            self._store.read_render_rebuild_page,
            session_id=params["session_id"],
            section=params["section"],
            after=params["after"],
            limit=params["limit"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_render_shadow_candidates(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be between 1 and 100")
        revision = request.params["revision"]
        if revision is not None and (not isinstance(revision, str) or not 0 < len(revision) <= 128):
            return self._error(request, "invalid_request", "revision must be null or a short string")
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.list_render_shadow_candidates, limit=limit, revision=revision)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _record_render_shadow(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        from zerg.catalogd.store_mixins.render_shadow import SHADOW_OUTCOMES

        results = request.params["results"]
        required = {"envelope_id", "session_id", "provider", "source_epoch", "range_start", "outcome", "normalizer_revision"}
        if (
            not isinstance(results, list)
            or len(results) > 5_000
            or not all(
                isinstance(item, dict)
                and required <= set(item)
                and item["outcome"] in SHADOW_OUTCOMES
                and all(isinstance(item[key], str) for key in required - {"range_start"})
                and type(item["range_start"]) is int
                and (item.get("elapsed_us") is None or type(item["elapsed_us"]) is int)
                and (item.get("detail") is None or isinstance(item["detail"], str))
                for item in results
            )
        ):
            return self._error(request, "invalid_request", "render.shadow.record.v2 results are invalid")
        assert self._store is not None
        result = await self._run_store(self._store.record_render_shadow, lane=DERIVED, results=tuple(results))
        return CatalogRpcResponse(id=request.id, result=result)

    async def _commit_host_render_objects(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """Render objects the Runtime Host built from raw, into a host generation."""
        params = request.params
        try:
            session_id = str(_canonical_uuid(params["session_id"], "session_id"))
            generation_id = str(_canonical_uuid(params["generation_id"], "generation_id"))
            parser_revision = canonical_text(params["parser_revision"], field="parser_revision", maximum_bytes=128)
            ordering_revision = canonical_text(params["ordering_revision"], field="ordering_revision", maximum_bytes=128)
            if type(params["promote"]) is not bool:
                raise ValueError("promote must be a boolean")
            items = params["objects"]
            if not isinstance(items, list) or len(items) > 1_000:
                raise ValueError("objects must hold at most 1000 render manifests")
            objects = []
            for item in items:
                if not isinstance(item, dict) or not _is_hash(item.get("source_envelope_id")):
                    raise ValueError("each object needs a source_envelope_id")
                manifest = {key: value for key, value in item.items() if key != "source_envelope_id"}
                manifest.update(generation_id=generation_id, parser_revision=parser_revision, ordering_revision=ordering_revision)
                validated = _validate_render_manifest(manifest, render_state="ready")
                assert validated is not None
                if validated.get("render_source") is None:
                    raise ValueError("a host commit object names its render_source")
                validated["source_envelope_id"] = item["source_envelope_id"]
                objects.append(validated)
        except (KeyError, ValueError) as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.commit_host_render_objects,
            lane=DERIVED,
            session_id=session_id,
            generation_id=generation_id,
            parser_revision=parser_revision,
            ordering_revision=ordering_revision,
            objects=tuple(objects),
            promote=params["promote"],
        )
        if result.get("session_deleted"):
            return self._error(request, "session_deleted", "session has a durable deletion fence")
        if result.get("not_found"):
            return self._error(request, "not_found", "session was not found")
        if result.get("conflict"):
            return self._error(request, "conflict", str(result.get("reason") or "host render commit conflicts with the catalog"))
        return CatalogRpcResponse(id=request.id, result=result)

    async def _render_shadow_summary(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        result = await self._run_projector_read_store(self._store.render_shadow_summary)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_transcript_chunks(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_transcript_chunks, session_id=session_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _select_transcript_chunks(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """The chunk index rows a partial materialization needs (``select_transcript_chunks``)."""
        params = request.params
        allowed = {"session_id", "since", "before", "before_limit", "cover", "probes", "pinned"}

        def place(value: object) -> tuple[str, str] | None:
            if value is None:
                return None
            if not isinstance(value, list) or len(value) != 2 or not all(isinstance(part, str) for part in value):
                raise ValueError("a place is [order, row_id]")
            return (value[0], value[1])

        try:
            if not set(params) <= allowed or "session_id" not in params or not _is_canonical_uuid(params["session_id"]):
                raise ValueError("session_id is required and must be a canonical UUID")
            since = place(params.get("since"))
            before = place(params.get("before"))
            before_limit = params.get("before_limit", 0)
            cover = params.get("cover", [])
            probes = params.get("probes", [])
            pinned = params.get("pinned", False)
            if type(before_limit) is not int or not 0 <= before_limit <= MAX_TRANSCRIPT_CHUNK_WRITE:
                raise ValueError("before_limit is out of range")
            if not isinstance(cover, list) or not isinstance(probes, list) or len(cover) + len(probes) > MAX_TRANSCRIPT_CHUNK_PROBES:
                raise ValueError("cover and probes must be bounded lists")
            covered = tuple(place(item) for item in cover)
            if not all(isinstance(key, str) and key for key in probes) or type(pinned) is not bool:
                raise ValueError("probes must be strings and pinned a boolean")
        except ValueError as exc:
            return self._error(request, "invalid_request", f"storage.session.transcript_chunks.select.v2: {exc}")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.select_transcript_chunks,
            session_id=params["session_id"],
            since=since,
            before=before,
            before_limit=before_limit,
            cover=covered,
            probes=tuple(probes),
            pinned=pinned,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_unmaterialized_transcripts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        before = request.params["before"]
        limit = request.params["limit"]
        if (
            type(limit) is not int
            or not 1 <= limit <= 1_000
            or not (
                before is None or (isinstance(before, list) and len(before) == 2 and all(isinstance(part, str) and part for part in before))
            )
        ):
            return self._error(request, "invalid_request", "before must be null or [last_activity_at, session_id] and limit 1 to 1000")
        if before is not None:
            try:
                _parse_datetime(before[0], "before")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_unmaterialized_transcripts, before=tuple(before) if before is not None else None, limit=limit
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _transcript_chunks_known_batch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        hashes = request.params["object_hashes"]
        if not isinstance(hashes, list) or not 1 <= len(hashes) <= 5_000 or not all(_is_hash(value) for value in hashes):
            return self._error(request, "invalid_request", "object_hashes must be 1 to 5000 SHA-256 hex digests")
        assert self._store is not None
        result = await self._run_read_store(self._store.transcript_chunks_known_batch, object_hashes=tuple(hashes))
        return CatalogRpcResponse(id=request.id, result=result)

    async def _window_transcript_chunks(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """The chunk index rows one window or changes read needs (transcript-replica.md, contract 6 and 7)."""
        params = request.params
        session_id = params["session_id"]
        before = params["before"]
        min_rows = params["min_rows"]
        since = params["since"]
        max_chunks = params["max_chunks"]
        if (
            not _is_canonical_uuid(session_id)
            or not (
                before is None or (isinstance(before, list) and len(before) == 2 and all(isinstance(part, str) and part for part in before))
            )
            or type(min_rows) is not int
            or min_rows < 0
            or not (since is None or (type(since) is int and since >= 0))
            or type(max_chunks) is not int
            or not 1 <= max_chunks <= MAX_TRANSCRIPT_CHUNK_WINDOW
        ):
            return self._error(request, "invalid_request", "storage.session.transcript_chunks.window.v2 parameters are invalid")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.window_transcript_chunks,
            session_id=session_id,
            before=tuple(before) if before is not None else None,
            min_rows=min_rows,
            since=since,
            max_chunks=max_chunks,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _write_transcript_chunks(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """Replace some of a session's transcript chunks, guarded by its revision (transcript-replica.md)."""
        params = request.params
        session_id = params["session_id"]
        base_revision = params["base_revision"]
        delete_chunk_ids = params["delete_chunk_ids"]
        chunks = params["chunks"]
        text_fields = ("first_order", "first_row_id", "last_order", "last_row_id", "object_path")
        count_fields = ("row_count", "compressed_size", "uncompressed_size")
        if (
            not _is_canonical_uuid(session_id)
            or type(base_revision) is not int
            or base_revision < 0
            or not isinstance(delete_chunk_ids, list)
            or not all(type(chunk_id) is int for chunk_id in delete_chunk_ids)
            or not isinstance(chunks, list)
            or len(chunks) + len(delete_chunk_ids) > 2 * MAX_TRANSCRIPT_CHUNK_WRITE
            or not all(
                isinstance(chunk, dict)
                and set(chunk) == set(TRANSCRIPT_CHUNK_WRITE_FIELDS)
                and all(isinstance(chunk[name], str) and chunk[name] for name in text_fields)
                and isinstance(chunk["id_filter"], str)
                and len(chunk["id_filter"]) == TRANSCRIPT_CHUNK_FILTER_HEX
                and all(char in "0123456789abcdef" for char in chunk["id_filter"])
                and type(chunk["pinned"]) is bool
                and all(type(chunk[name]) is int and chunk[name] > 0 for name in count_fields)
                and _is_hash(chunk["object_hash"])
                and chunk["object_path"].startswith(f"transcript/v1/{session_id}/")
                and chunk["object_hash"] in chunk["object_path"]
                for chunk in chunks
            )
        ):
            return self._error(request, "invalid_request", "storage.session.transcript_chunks.write.v2 parameters are invalid")
        assert self._store is not None
        result = await self._run_store(
            self._store.write_transcript_chunks,
            lane=DERIVED,
            session_id=session_id,
            base_revision=base_revision,
            delete_chunk_ids=tuple(delete_chunk_ids),
            chunks=tuple(chunks),
        )
        if result.get("session_deleted"):
            return self._error(request, "session_deleted", "session has a durable deletion fence")
        if result.get("not_found"):
            return self._error(request, "not_found", "session was not found")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _insert_session_provider_facts(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        """Facts for an envelope the catalog already holds: an exact replay or a backfill."""
        expected = {"session_id", "source_epoch", "provider_facts"}
        if set(request.params) != expected or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.provider_facts.insert.v2 has invalid parameters")
        if not _is_canonical_uuid(request.params.get("source_epoch")):
            return self._error(request, "invalid_request", "session.provider_facts.insert.v2 requires a canonical source_epoch")
        raw_facts = request.params["provider_facts"]
        # Provider facts stay strict here. A capture witness is the laptop's
        # record of what it read: one the commit path dropped (too large) must
        # not turn a later exact replay of the same bytes into a rejection that
        # blocks the source, so a bad one is dropped and named.
        capture = (
            [item for item in raw_facts if isinstance(item, dict) and str(item.get("kind", "")).startswith("capture.")]
            if isinstance(raw_facts, list)
            else []
        )
        provider = [item for item in raw_facts if item not in capture] if isinstance(raw_facts, list) else raw_facts
        try:
            facts = _validate_provider_facts(provider)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        kept_capture, dropped_capture = _partition_provider_facts(capture)
        if dropped_capture:
            logger.warning(
                "session.provider_facts.insert.v2 dropped %d capture fact(s) for session %s: %s",
                len(dropped_capture),
                request.params.get("session_id"),
                "; ".join(dropped_capture[:3]),
            )
        facts = (*facts, *kept_capture)
        assert self._store is not None
        result = await self._run_store(
            self._store.insert_session_provider_facts,
            session_id=request.params["session_id"],
            source_epoch=request.params["source_epoch"],
            provider_facts=facts,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _link_input_receipts_to_events(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {"session_id", "candidates", "observed_at"}
        if set(request.params) != expected or not _is_canonical_uuid(request.params.get("session_id")):
            return self._error(request, "invalid_request", "session.input.link_events.v2 has invalid parameters")
        try:
            candidates = _input_link_candidates(request.params.get("candidates"))
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.link_input_receipts_to_events,
            session_id=request.params["session_id"],
            candidates=candidates,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _cancel_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if not _is_canonical_uuid(request.params["receipt_id"]):
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        assert self._store is not None
        result = await self._run_store(
            self._store.cancel_input_receipt,
            session_id=request.params["session_id"],
            receipt_id=request.params["receipt_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _withdraw_refused_steer_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not _is_canonical_uuid(request.params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if not _is_canonical_uuid(request.params["receipt_id"]):
            return self._error(request, "invalid_request", "receipt_id must be a canonical UUID")
        if not _is_string(request.params["delivery_request_id"], maximum=64):
            return self._error(request, "invalid_request", "delivery_request_id must contain 1 to 64 characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.withdraw_refused_steer_receipt,
            session_id=request.params["session_id"],
            receipt_id=request.params["receipt_id"],
            delivery_request_id=request.params["delivery_request_id"],
        )
        return CatalogRpcResponse(id=request.id, result=result)
