"""CatalogDaemon RPC handlers for timeline, session reads/snapshots, preferences, and machine summaries."""

from __future__ import annotations

import uuid

from zerg.catalogd.handlers._base import _DaemonHandlerBase
from zerg.catalogd.handlers.validators import _canonical_uuid
from zerg.catalogd.handlers.validators import _is_canonical_uuid
from zerg.catalogd.handlers.validators import _parse_datetime
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.writer_lanes import INTERACTIVE


class SessionsHandlersMixin(_DaemonHandlerBase):
    async def _search_session_titles(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        # Older callers omitted the optional machine scope. Treat that shape
        # as an unscoped search while accepting the explicit nullable field.
        params.setdefault("device_id", None)
        expected = {
            "owner_id",
            "query",
            "project",
            "provider",
            "environment",
            "device_id",
            "include_test",
            "include_automation",
            "days_back",
            "limit",
        }
        if set(params) != expected:
            return self._error(request, "invalid_request", "session.titles.search.v2 has invalid parameters")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["query"], str):
            return self._error(request, "invalid_request", "query must be a string")
        for field, maximum in (("project", 255), ("provider", 64), ("environment", 32), ("device_id", 255)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or not value or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or contain 1 to {maximum} characters")
        for field in ("include_test", "include_automation"):
            if type(params[field]) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if params["days_back"] is not None and (type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 3_650):
            return self._error(request, "invalid_request", "days_back must be null or an integer from 1 through 3650")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 200")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_session_timeline,
            project=params["project"],
            provider=params["provider"],
            environment=params["environment"],
            include_test=params["include_test"],
            hide_autonomous=True,
            include_automation=params["include_automation"],
            device_id=params["device_id"],
            days_back=params["days_back"],
            limit=params["limit"],
            offset=0,
            owner_id=params["owner_id"],
            title_query=params["query"],
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_timeline(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        expected = {
            "project",
            "provider",
            "environment",
            "include_test",
            "hide_autonomous",
            "include_automation",
            "include_hidden",
            "device_id",
            "days_back",
            "limit",
            "offset",
        }
        params = dict(request.params)
        params.setdefault("include_hidden", False)
        canonical_expected = expected | {"owner_id", "include_state_heads"}
        session_ids = params.pop("session_ids", None)
        if set(params) not in (expected, canonical_expected):
            return self._error(request, "invalid_request", "session.timeline.list.v2 has invalid parameters")
        if session_ids is not None:
            if set(params) != canonical_expected:
                return self._error(request, "invalid_request", "session_ids requires an owner-scoped canonical read")
            if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 200:
                return self._error(request, "invalid_request", "session_ids must list 1 to 200 session ids")
            for value in session_ids:
                try:
                    canonical = str(uuid.UUID(value)) if isinstance(value, str) else None
                except ValueError:
                    canonical = None
                if canonical != value:
                    return self._error(request, "invalid_request", "session_ids must be canonical UUIDs")
        for field, maximum in (("project", 255), ("provider", 64), ("environment", 32), ("device_id", 255)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or not value or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or contain 1 to {maximum} characters")
        for field in ("include_test", "hide_autonomous", "include_automation", "include_hidden"):
            if type(params.get(field, False)) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 3_650:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 3650")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 200")
        if type(params["offset"]) is not int or not 0 <= params["offset"] <= 1_000_000:
            return self._error(request, "invalid_request", "offset must be an integer from 0 through 1000000")
        if set(params) == canonical_expected:
            if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
                return self._error(request, "invalid_request", "owner_id must be a positive integer")
            if params["include_state_heads"] is not True:
                return self._error(request, "invalid_request", "include_state_heads must be true")
        assert self._store is not None
        # Timeline is a read-only snapshot. Keep it on the read executor so a
        # projector claim/commit cannot queue the launch visibility path behind
        # the catalog writer.
        if session_ids is not None:
            # Kept as a tuple so the coalescing key stays hashable.
            params["session_ids"] = tuple(sorted(set(session_ids)))
        result = await self._coalesced_timeline_read(params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_id"}, {"session_id", "owner_id"}):
            return self._error(request, "invalid_request", "session.read.v2 requires session_id and optional owner_id")
        session_id = request.params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        assert self._store is not None
        owner_id = request.params.get("owner_id")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        result = await self._coalesced_session_detail_read(
            "session.read.v2",
            self._store.read_session,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_session_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        owner_id = request.params["owner_id"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._coalesced_session_detail_read(
            "session.shadow_state.read.v2",
            self._store.read_shadow_session_state,
            session_id=session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_session_state_health(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_shadow_session_state_health, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_shadow_sessions_state(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_ids = request.params["session_ids"]
        owner_id = request.params["owner_id"]
        if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 20:
            return self._error(request, "invalid_request", "session_ids must contain 1 to 20 UUIDs")
        if len(set(session_ids)) != len(session_ids) or any(not _is_canonical_uuid(value) for value in session_ids):
            return self._error(request, "invalid_request", "session_ids must be unique canonical UUIDs")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_shadow_sessions_state,
            session_ids=session_ids,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) not in ({"session_ids"}, {"session_ids", "owner_id"}):
            return self._error(request, "invalid_request", "session.read.batch.v2 has invalid parameters")
        session_ids = request.params["session_ids"]
        if not isinstance(session_ids, list) or not 1 <= len(session_ids) <= 20:
            return self._error(request, "invalid_request", "session_ids must contain 1 to 20 UUIDs")
        if len(set(session_ids)) != len(session_ids) or any(not _is_canonical_uuid(value) for value in session_ids):
            return self._error(request, "invalid_request", "session_ids must be unique canonical UUIDs")
        owner_id = request.params.get("owner_id")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_sessions, session_ids=session_ids, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _update_session_preferences(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"session_id", "owner_id", "observed_at"}
        optional = {
            "done",
            "done_through",
            "notification_muted",
            "user_hidden_from_timeline",
            "last_read_at",
            "last_user_input_at",
        }
        if not required <= set(request.params) <= (required | optional):
            return self._error(request, "invalid_request", "session.preferences.update.v2 has invalid parameters")
        params = {key: None for key in optional}
        params.update(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["done"] is not None and type(params["done"]) is not bool:
            return self._error(request, "invalid_request", "done must be a boolean or null")
        if params["done_through"] is not None and params["done"] is not True:
            return self._error(request, "invalid_request", "done_through requires done=true")
        if params["notification_muted"] is not None and type(params["notification_muted"]) is not bool:
            return self._error(request, "invalid_request", "notification_muted must be a boolean or null")
        if params["user_hidden_from_timeline"] is not None and type(params["user_hidden_from_timeline"]) is not bool:
            return self._error(request, "invalid_request", "user_hidden_from_timeline must be a boolean or null")
        if all(
            params[field] is None
            for field in ("done", "notification_muted", "user_hidden_from_timeline", "last_read_at", "last_user_input_at")
        ):
            return self._error(request, "invalid_request", "at least one preference must be provided")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
            if params["done_through"] is not None:
                params["done_through"] = _parse_datetime(params["done_through"], "done_through")
            if params["last_read_at"] is not None:
                params["last_read_at"] = _parse_datetime(params["last_read_at"], "last_read_at")
            if params["last_user_input_at"] is not None:
                params["last_user_input_at"] = _parse_datetime(params["last_user_input_at"], "last_user_input_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.update_session_preferences, lane=INTERACTIVE, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_active_sessions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        limit = request.params["limit"]
        days_back = request.params["days_back"]
        if type(limit) is not int or not 1 <= limit <= 1_000:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 1000")
        if type(days_back) is not int or not 1 <= days_back <= 90:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 90")
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_active_session_ids,
            limit=limit,
            days_back=days_back,
            observed_at=observed_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_cutover_consistency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            observed_at = _parse_datetime(request.params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # A cutover is control traffic: it must not queue behind the timeline
        # replays of every reconnecting client, nor behind projector work.
        result = await self._run_control_read_store(self._store.read_cutover_consistency, observed_at=observed_at)
        return CatalogRpcResponse(
            id=request.id,
            result={**result, "schema_generation": self._schema_generation, "ready": True},
        )

    async def _resolve_session_prefix(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        prefix = request.params["prefix"]
        owner_id = request.params["owner_id"]
        if (
            not isinstance(prefix, str)
            or not 1 <= len(prefix) <= 36
            or prefix != prefix.strip().lower()
            or any(character not in "0123456789abcdef-" for character in prefix)
        ):
            return self._error(request, "invalid_request", "prefix must be 1 to 36 lowercase UUID characters")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.resolve_session_prefix, prefix=prefix, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_session_alias(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        provider_session_id = request.params["provider_session_id"]
        owner_id = request.params["owner_id"]
        # Provider-native ids are UUIDs for Claude but provider-shaped strings
        # elsewhere (Codex rollouts, OpenCode), so bound rather than parse.
        if (
            not isinstance(provider_session_id, str)
            or not 1 <= len(provider_session_id) <= 256
            or provider_session_id != provider_session_id.strip()
        ):
            return self._error(request, "invalid_request", "provider_session_id must be a trimmed string of 1 to 256 characters")
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.resolve_session_alias,
            provider_session_id=provider_session_id,
            owner_id=owner_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_session_subagents(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) - {"session_id", "owner_id", "limit"} or not {"session_id", "owner_id"} <= set(request.params):
            return self._error(request, "invalid_request", "session.subagents.list.v2 requires session_id and owner_id")
        try:
            session_id = str(_canonical_uuid(request.params["session_id"], "session_id"))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        owner_id = request.params["owner_id"]
        if not isinstance(owner_id, str) or not owner_id.strip() or len(owner_id.encode("utf-8")) > 64:
            return self._error(request, "invalid_request", "owner_id must be a non-empty bounded string")
        limit = request.params.get("limit", 200)
        if type(limit) is not int or not 1 <= limit <= 500:
            return self._error(request, "invalid_request", "limit must be between 1 and 500")
        assert self._store is not None
        # The page reads this beside every transcript read, and two tabs (or a
        # tab and its own retry) ask for the same list at once.
        result = await self._coalesced_session_detail_read(
            "session.subagents.list.v2",
            self._store.list_session_subagents,
            session_id=session_id,
            owner_id=owner_id,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_enrollments(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        include_tokenless = request.params["include_tokenless"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_tokenless) is not bool:
            return self._error(request, "invalid_request", "include_tokenless must be a boolean")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_enrollments, owner_id=owner_id, include_tokenless=include_tokenless)
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "machine enrollment list exceeds the catalog bound")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_heartbeats(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        device_id = request.params["device_id"]
        recent_after = request.params["recent_after"]
        limit = request.params["limit"]
        include_tokenless = request.params["include_tokenless"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_tokenless) is not bool:
            return self._error(request, "invalid_request", "include_tokenless must be a boolean")
        if device_id is not None and (not isinstance(device_id, str) or not 1 <= len(device_id) <= 255 or device_id != device_id.strip()):
            return self._error(request, "invalid_request", "device_id must be null or a bounded trimmed string")
        if recent_after is not None:
            try:
                recent_after = _parse_datetime(recent_after, "recent_after")
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        if type(limit) is not int or not 1 <= limit <= 100:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 100")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_machine_heartbeats,
            owner_id=owner_id,
            device_id=device_id,
            recent_after=recent_after,
            limit=limit,
            include_tokenless=include_tokenless,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_machine_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        utc_offset_minutes = request.params["utc_offset_minutes"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 30:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 30")
        if type(utc_offset_minutes) is not int or not -840 <= utc_offset_minutes <= 840:
            return self._error(request, "invalid_request", "utc_offset_minutes must be an integer from -840 through 840")
        assert self._store is not None
        # The default timeline visibility: the same sessions a person sees on
        # the Timeline, so machine counts never disagree with it.
        result = await self._run_read_store(
            self._store.list_session_timeline,
            project=None,
            provider=None,
            environment=None,
            include_test=False,
            hide_autonomous=True,
            include_automation=False,
            include_hidden=False,
            device_id=None,
            days_back=days_back,
            limit=1,
            offset=0,
            owner_id=owner_id,
            machine_activity=True,
            utc_offset_minutes=utc_offset_minutes,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _summarize_provider_versions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 90:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 90")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.summarize_provider_versions,
            owner_id=owner_id,
            days_back=days_back,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_models(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not 1 <= len(params["device_id"]) <= 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 50:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 50")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_models, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_provider_recency(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        days_back = request.params["days_back"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(days_back) is not int or not 1 <= days_back <= 180:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 180")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_provider_recency, owner_id=owner_id, days_back=days_back)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_machine_workspaces(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not 1 <= len(params["device_id"]) <= 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 50:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 50")
        if type(params["days_back"]) is not int or not 1 <= params["days_back"] <= 180:
            return self._error(request, "invalid_request", "days_back must be an integer from 1 through 180")
        assert self._store is not None
        result = await self._run_read_store(self._store.list_machine_workspaces, **params)
        return CatalogRpcResponse(id=request.id, result=result)
