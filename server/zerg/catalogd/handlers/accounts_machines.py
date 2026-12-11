"""CatalogDaemon RPC handlers for auth, users, devices, heartbeats, presence, and APNs."""

from __future__ import annotations

import asyncio
import logging
import uuid
from typing import Any

from zerg.catalogd.handlers._base import _DaemonHandlerBase
from zerg.catalogd.handlers.validators import _canonical_uuid
from zerg.catalogd.handlers.validators import _is_hash
from zerg.catalogd.handlers.validators import _is_string
from zerg.catalogd.handlers.validators import _parse_datetime
from zerg.catalogd.handlers.validators import _validate_heartbeat_stamp
from zerg.catalogd.handlers.validators import _validate_managed_lease
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.store import prepare_heartbeat_evidence
from zerg.storage_v2.fields import bounded_text

_DEVICE_TOUCH_WAIT_SECONDS = 0.2
logger = logging.getLogger(__name__)


class AccountsMachinesHandlersMixin(_DaemonHandlerBase):
    async def _authenticate_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        token_hash = request.params["token_hash"]
        if not isinstance(token_hash, str) or len(token_hash) != 64 or any(character not in "0123456789abcdef" for character in token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        assert self._store is not None
        result = await self._run_control_read_store(
            self._store.authenticate_device,
            token_hash=token_hash,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _get_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        user_id = request.params["user_id"]
        touch = request.params["touch_last_login"]
        if type(user_id) is not int or user_id <= 0:
            return self._error(request, "invalid_request", "user_id must be a positive integer")
        if type(touch) is not bool:
            return self._error(request, "invalid_request", "touch_last_login must be a boolean")
        assert self._store is not None
        # Resolve on the read pool always; take the writer only when a stamp is
        # actually owed. Routing on the flag meant an authenticated read held
        # the single writer for a write that never happened.
        result = await self._run_control_read_store(self._store.get_user, user_id=user_id, touch_last_login=touch)
        if result.pop("touch_due", False):
            stamped = await self._run_store(self._store.touch_user_login, user_id=user_id)
            result["changed"] = stamped["changed"]
            result["commit_seq"] = stamped["commit_seq"]
            if "user" in stamped:
                result["user"] = stamped["user"]
        return CatalogRpcResponse(id=request.id, result=result)

    async def _get_active_owner(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_control_read_store(self._store.get_active_owner),
        )

    async def _ensure_single_tenant_owner(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_string(params["email"], maximum=320) or not _is_string(params["provider"], maximum=64):
            return self._error(request, "invalid_request", "email and provider must be non-empty bounded strings")
        if params["provider_user_id"] is not None and not _is_string(params["provider_user_id"], maximum=255):
            return self._error(request, "invalid_request", "provider_user_id must be a non-empty string or null")
        assert self._store is not None
        result = await self._run_store(self._store.ensure_single_tenant_owner, allow_closed=True, **params)
        if conflict := result.get("conflict"):
            return self._error(
                request,
                "conflict",
                "single-tenant catalog invariant failed",
                details={"reason": conflict},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        token_hash = request.params["token_hash"]
        touch = request.params["touch_last_used"]
        interval = request.params["touch_interval_seconds"]
        if not _is_hash(token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        if type(touch) is not bool:
            return self._error(request, "invalid_request", "touch_last_used must be a boolean")
        if type(interval) is not int or not 0 <= interval <= 86_400:
            return self._error(request, "invalid_request", "touch_interval_seconds must be an integer from 0 through 86400")
        assert self._store is not None
        result = await self._run_control_read_store(
            self._store.resolve_device,
            token_hash=token_hash,
            touch_last_used=touch,
            touch_interval_seconds=interval,
        )
        token_id = result.pop("device_token_id", None)
        if result.pop("touch_due", False) and token_id is not None:
            # The stamp renews the token's idle expiry. Authenticating must never
            # fail or stall because the single writer is busy (bulk ingest holds
            # it for seconds): wait briefly for the stamp, and if the writer is
            # not free let it finish in the background.
            task = asyncio.create_task(self._stamp_device_token(token_id, interval))
            self._device_touch_tasks.add(task)
            task.add_done_callback(self._device_touch_tasks.discard)
            done, _pending = await asyncio.wait({task}, timeout=_DEVICE_TOUCH_WAIT_SECONDS)
            stamped = task.result() if task in done else None
            if stamped is not None:
                result["changed"] = stamped["changed"]
                result["commit_seq"] = stamped["commit_seq"]
                if stamped.get("last_used_at") is not None and isinstance(result.get("token"), dict):
                    result["token"]["last_used_at"] = stamped["last_used_at"]
        return CatalogRpcResponse(id=request.id, result=result)

    async def _stamp_device_token(self, token_id: str, interval: int) -> dict[str, Any] | None:
        try:
            return await self._run_store(self._store.touch_device_token, token_id=token_id, touch_interval_seconds=interval)
        except Exception:  # noqa: BLE001
            logger.debug("device token last_used stamp skipped", exc_info=True)
            return None

    async def _get_cp_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["cp_user_id"]) is not int or params["cp_user_id"] <= 0:
            return self._error(request, "invalid_request", "cp_user_id must be a positive integer")
        if not _is_string(params["email"], maximum=320):
            return self._error(request, "invalid_request", "email must contain 1 to 320 characters")
        if type(params["email_verified"]) is not bool:
            return self._error(request, "invalid_request", "email_verified must be a boolean")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        assert self._store is not None
        result = await self._run_control_read_store(self._store.get_cp_user, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_cp_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["cp_user_id"]) is not int or params["cp_user_id"] <= 0:
            return self._error(request, "invalid_request", "cp_user_id must be a positive integer")
        if not _is_string(params["email"], maximum=320):
            return self._error(request, "invalid_request", "email must contain 1 to 320 characters")
        if type(params["email_verified"]) is not bool:
            return self._error(request, "invalid_request", "email_verified must be a boolean")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        assert self._store is not None
        result = await self._run_store(self._store.resolve_cp_user, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "control-plane identity conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_local_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if not _is_string(params["email"], maximum=320) or not _is_string(params["provider"], maximum=64):
            return self._error(request, "invalid_request", "email and provider must be non-empty bounded strings")
        if params["provider_user_id"] is not None and not _is_string(params["provider_user_id"], maximum=255):
            return self._error(request, "invalid_request", "provider_user_id must be a non-empty string or null")
        if params["role"] not in {"USER", "ADMIN"}:
            return self._error(request, "invalid_request", "role must be USER or ADMIN")
        for field in ("adopt_existing", "require_email_match", "promote_role"):
            if type(params[field]) is not bool:
                return self._error(request, "invalid_request", f"{field} must be a boolean")
        if params["max_users"] is not None and (type(params["max_users"]) is not int or params["max_users"] <= 0):
            return self._error(request, "invalid_request", "max_users must be a positive integer or null")
        assert self._store is not None
        result = await self._run_store(self._store.resolve_local_user, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "local identity conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _update_user(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = request.params
        if type(params["user_id"]) is not int or params["user_id"] <= 0:
            return self._error(request, "invalid_request", "user_id must be a positive integer")
        for field in ("display_name", "avatar_url"):
            if params[field] is not None and not isinstance(params[field], str):
                return self._error(request, "invalid_request", f"{field} must be a string or null")
        if params["prefs"] is not None and not isinstance(params["prefs"], dict):
            return self._error(request, "invalid_request", "prefs must be an object or null")
        mask = params["update_mask"]
        if (
            not isinstance(mask, list)
            or any(not isinstance(item, str) for item in mask)
            or len(mask) != len(set(mask))
            or not set(mask) <= {"display_name", "avatar_url", "prefs"}
        ):
            return self._error(request, "invalid_request", "update_mask must contain unique profile field names")
        assert self._store is not None
        result = await self._run_store(self._store.update_user, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_refresh(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["user_id"]) is not int or params["user_id"] <= 0 or not _is_hash(params["token_hash"]):
            return self._error(request, "invalid_request", "user_id or token_hash is invalid")
        if not _is_string(params["family_id"], maximum=64):
            return self._error(request, "invalid_request", "family_id must contain 1 to 64 characters")
        if params["parent_id"] is not None and (type(params["parent_id"]) is not int or params["parent_id"] <= 0):
            return self._error(request, "invalid_request", "parent_id must be a positive integer or null")
        try:
            for field in ("created_at", "absolute_expires_at", "idle_expires_at"):
                params[field] = _parse_datetime(params[field], field)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if not params["created_at"] < params["idle_expires_at"] <= params["absolute_expires_at"]:
            return self._error(request, "invalid_request", "refresh expiry ordering is invalid")
        assert self._store is not None
        result = await self._run_store(self._store.create_refresh_session, **params)
        if not_found := result.get("not_found"):
            return self._error(
                request,
                "conflict",
                "refresh session owner does not exist",
                details={"reason": f"{not_found}_not_found"},
            )
        if result.get("created") is False and result.get("exact_replay") is False:
            return self._error(
                request,
                "conflict",
                "token_hash already exists with different attributes",
                details={"reason": "token_hash_collision"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _rotate_refresh(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_hash(params["token_hash"]) or not _is_hash(params["next_token_hash"]):
            return self._error(request, "invalid_request", "refresh token hashes must be lowercase hexadecimal SHA-256 values")
        if params["token_hash"] == params["next_token_hash"]:
            return self._error(request, "invalid_request", "next_token_hash must differ from token_hash")
        if type(params["reuse_grace_seconds"]) is not int or not 0 <= params["reuse_grace_seconds"] <= 300:
            return self._error(request, "invalid_request", "reuse_grace_seconds must be an integer from 0 through 300")
        try:
            params["now"] = _parse_datetime(params["now"], "now")
            params["idle_expires_at"] = _parse_datetime(params["idle_expires_at"], "idle_expires_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        if params["idle_expires_at"] <= params["now"]:
            return self._error(request, "invalid_request", "idle_expires_at must be after now")
        assert self._store is not None
        result = await self._run_store(self._store.rotate_refresh_session, **params)
        if conflict := result.get("conflict"):
            return self._error(request, "conflict", "refresh rotation conflicts with catalog state", details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _revoke_refresh_family(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"token_hash", "now"} or not _is_hash(request.params.get("token_hash")):
            return self._error(request, "invalid_request", "auth.refresh.revoke_family.v2 requires token_hash and now")
        try:
            now = _parse_datetime(request.params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.revoke_refresh_family, token_hash=request.params["token_hash"], now=now)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _revoke_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        token_id = request.params["token_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(token_id, str) or not token_id or len(token_id) > 255:
            return self._error(request, "invalid_request", "token_id must be a non-empty string")
        assert self._store is not None
        result = await self._run_store(
            self._store.revoke_device,
            owner_id=owner_id,
            token_id=token_id,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        token_id = request.params["token_id"]
        device_id = request.params["device_id"]
        token_hash = request.params["token_hash"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            parsed_token_id = uuid.UUID(token_id) if isinstance(token_id, str) else None
        except ValueError:
            parsed_token_id = None
        if parsed_token_id is None or str(parsed_token_id) != token_id:
            return self._error(request, "invalid_request", "token_id must be a canonical UUID")
        if not isinstance(device_id, str) or not device_id or len(device_id) > 255:
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        if not isinstance(token_hash, str) or len(token_hash) != 64 or any(character not in "0123456789abcdef" for character in token_hash):
            return self._error(request, "invalid_request", "token_hash must be 64 lowercase hexadecimal characters")
        assert self._store is not None
        result = await self._run_store(
            self._store.create_device,
            owner_id=owner_id,
            token_id=token_id,
            device_id=device_id,
            token_hash=token_hash,
        )
        if result.get("exact_replay") is False and result.get("token_id") == token_id and result.get("created") is False:
            return self._error(request, "conflict", "token_id already exists with different attributes")
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "device token limit reached")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_devices(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        include_revoked = request.params["include_revoked"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(include_revoked) is not bool:
            return self._error(request, "invalid_request", "include_revoked must be a boolean")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.list_devices,
            owner_id=owner_id,
            include_revoked=include_revoked,
        )
        if result.get("limit_exceeded") is True:
            return self._error(request, "resource_exhausted", "device token list exceeds the catalog bound")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_machine_heartbeat(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        required = {"heartbeat", "managed_leases", "managed_leases_present", "owner_id"}
        if not required <= set(request.params) or set(request.params) - required - {"machine_evidence"}:
            return self._error(request, "invalid_request", "machine.heartbeat.apply.v2 has invalid parameters")
        heartbeat = request.params["heartbeat"]
        # Evidence is optional bulk data the reducer consumes; its content is
        # validated inside the reducer so a bad payload costs evidence, never
        # liveness.
        evidence = request.params.get("machine_evidence")
        leases = request.params["managed_leases"]
        snapshot_present = request.params["managed_leases_present"]
        owner_id = request.params["owner_id"]
        if not isinstance(heartbeat, dict):
            return self._error(request, "invalid_request", "heartbeat must be an object")
        # Evidence is bulk data the reducer consumes; its content is validated
        # inside the reducer so a bad payload costs evidence, never liveness.
        if evidence is not None and not isinstance(evidence, dict):
            return self._error(request, "invalid_request", "machine_evidence must be an object or null")
        if not isinstance(leases, list) or len(leases) > 512:
            return self._error(request, "invalid_request", "managed_leases must contain at most 512 rows")
        if type(snapshot_present) is not bool:
            return self._error(request, "invalid_request", "managed_leases_present must be a boolean")
        if owner_id is not None and (type(owner_id) is not int or owner_id <= 0):
            return self._error(request, "invalid_request", "owner_id must be a positive integer or null")
        try:
            parsed_heartbeat = _validate_heartbeat_stamp(heartbeat)
            parsed_leases = [_validate_managed_lease(row) for row in leases]
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        # Validating evidence is CPU work with no catalog state; doing it here
        # keeps it out of the single writer's hold.
        prepared_evidence = await asyncio.to_thread(prepare_heartbeat_evidence, evidence)
        result = await self._run_store(
            self._store.apply_machine_heartbeat,
            heartbeat=parsed_heartbeat,
            machine_evidence=evidence,
            prepared_evidence=prepared_evidence,
            managed_leases=parsed_leases,
            managed_leases_present=snapshot_present,
            owner_id=owner_id,
        )
        if result.get("idempotency_conflict") is True:
            return self._error(
                request,
                "conflict",
                "heartbeat idempotency identity was reused with different content",
                details={"reason": "idempotency_conflict"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_notification_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["client_id"], str) or not 8 <= len(params["client_id"]) <= 128:
            return self._error(request, "invalid_request", "client_id must contain 8 to 128 characters")
        if params["client_type"] != "web":
            return self._error(request, "invalid_request", "client_type is not recognized")
        if type(params["visible"]) is not bool:
            return self._error(request, "invalid_request", "visible must be a boolean")
        for field, maximum in (("route", 512), ("session_id", 80)):
            value = params[field]
            if value is not None and (not isinstance(value, str) or len(value) > maximum):
                return self._error(request, "invalid_request", f"{field} must be null or at most {maximum} characters")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_notification_presence, **params)
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "presence identity was reused with different content")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reclassify_session_origin(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        allowed = {"observed_at", "origin_kind", "session_id", "subagent_parent_session_id", "subagent_run_id"}
        required = {"observed_at", "origin_kind", "session_id"}
        if not required.issubset(params) or not set(params).issubset(allowed):
            return self._error(request, "invalid_request", "catalogd.session.reclassify_origin.v2 has invalid parameters")
        if not isinstance(params["session_id"], str) or not params["session_id"]:
            return self._error(request, "invalid_request", "session_id must be a non-empty string")
        if params["origin_kind"] not in ("hatch_automation", "test_or_canary"):
            return self._error(request, "invalid_request", "origin_kind must be hatch_automation or test_or_canary")
        parent_sid = params.get("subagent_parent_session_id")
        if parent_sid is not None:
            try:
                params["subagent_parent_session_id"] = str(_canonical_uuid(parent_sid, "subagent_parent_session_id"))
            except ValueError as exc:
                return self._error(request, "invalid_request", str(exc))
        run_id = params.get("subagent_run_id")
        if run_id is not None and (not isinstance(run_id, str) or len(run_id) > 255):
            return self._error(request, "invalid_request", "subagent_run_id must be a bounded string")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reclassify_session_origin, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _set_device_automation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if not isinstance(params["device_id"], str) or not params["device_id"].strip():
            return self._error(request, "invalid_request", "device_id must be a non-empty string")
        if type(params["automation"]) is not bool:
            return self._error(request, "invalid_request", "automation must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.set_device_automation, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_session_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not isinstance(params["session_id"], str) or not params["session_id"]:
            return self._error(request, "invalid_request", "session_id must be a non-empty string")
        if type(params["system_hidden"]) is not bool:
            return self._error(request, "invalid_request", "system_hidden must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_session_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _reconcile_all_session_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["apply"]) is not bool:
            return self._error(request, "invalid_request", "apply must be a boolean")
        try:
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.reconcile_all_session_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_visible_notification_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            threshold = _parse_datetime(request.params["threshold"], "threshold")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.recent_visible_web_presence,
            owner_id=owner_id,
            threshold=threshold,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_machine_presence_policy(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_machine_presence_policy, owner_id=owner_id)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_machine_presence(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["state"] not in {"active", "idle_5m", "idle_10m", "locked", "unknown"}:
            return self._error(request, "invalid_request", "machine presence state is invalid")
        idle_seconds = params["idle_seconds"]
        if idle_seconds is not None and (type(idle_seconds) is not int or not 0 <= idle_seconds <= 86_400):
            return self._error(request, "invalid_request", "idle_seconds is invalid")
        try:
            params["device_id"] = bounded_text(params["device_id"], "device_id", 255)
            params["source"] = bounded_text(params["source"], "source", 64)
            params["measured_at"] = _parse_datetime(params["measured_at"], "measured_at")
            params["received_at"] = _parse_datetime(params["received_at"], "received_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_machine_presence, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _record_machine_sleeps(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        raw_sleeps = params["sleeps"]
        if not isinstance(raw_sleeps, list) or not 1 <= len(raw_sleeps) <= 100:
            return self._error(request, "invalid_request", "sleeps must list 1 to 100 sleeps")
        try:
            device_id = bounded_text(params["device_id"], "device_id", 255)
            received_at = _parse_datetime(params["received_at"], "received_at")
            sleeps = []
            for raw in raw_sleeps:
                if not isinstance(raw, dict):
                    raise ValueError("each sleep must be an object")
                slept_at = _parse_datetime(raw.get("slept_at"), "slept_at")
                woke_at = _parse_datetime(raw.get("woke_at"), "woke_at")
                if woke_at <= slept_at:
                    raise ValueError("woke_at must be after slept_at")
                sleeps.append((slept_at, woke_at))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.record_machine_sleeps,
            owner_id=params["owner_id"],
            device_id=device_id,
            sleeps=sleeps,
            received_at=received_at,
        )
        # The sessions a new sleep shows in, read after the write commits (not
        # inside it) and only for sleeps this call recorded: a repeat report
        # changes no transcript.
        new_sleeps = result.pop("new_sleeps", None) or []
        result["affected_session_ids"] = (
            await self._run_read_store(
                self._store.sessions_working_across_sleeps, owner_id=params["owner_id"], device_id=device_id, sleeps=new_sleeps
            )
            if new_sleeps
            else []
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_machine_sleeps(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        limit = params["limit"]
        if type(limit) is not int or not 1 <= limit <= 500:
            return self._error(request, "invalid_request", "limit must be between 1 and 500")
        try:
            device_id = bounded_text(params["device_id"], "device_id", 255)
            since = _parse_datetime(params["since"], "since")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_machine_sleeps, owner_id=params["owner_id"], device_id=device_id, since=since, limit=limit
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_apns_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["platform"] not in {"ios", "ios_widget"} or params["push_environment"] not in {
            "sandbox",
            "production",
        }:
            return self._error(request, "invalid_request", "APNs platform or environment is invalid")
        try:
            params["registration_id"] = str(_canonical_uuid(params["registration_id"], "registration_id"))
            params["device_token"] = bounded_text(params["device_token"], "device_token", 255)
            if params["app_build_id"] is not None:
                params["app_build_id"] = bounded_text(params["app_build_id"], "app_build_id", 255)
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_apns_device, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _upsert_apns_live_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["push_environment"] not in {"sandbox", "production"}:
            return self._error(request, "invalid_request", "APNs environment is invalid")
        try:
            params["registration_id"] = str(_canonical_uuid(params["registration_id"], "registration_id"))
            params["session_id"] = str(_canonical_uuid(params["session_id"], "session_id"))
            params["activity_id"] = bounded_text(params["activity_id"], "activity_id", 255)
            params["push_token"] = bounded_text(params["push_token"], "push_token", 255)
            if params["app_build_id"] is not None:
                params["app_build_id"] = bounded_text(params["app_build_id"], "app_build_id", 255)
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.upsert_apns_live_activity, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _end_apns_live_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        try:
            activity_id = bounded_text(request.params["activity_id"], "activity_id", 255)
            ended_at = _parse_datetime(request.params["ended_at"], "ended_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.end_apns_live_activity,
            owner_id=owner_id,
            activity_id=activity_id,
            ended_at=ended_at,
        )
        return CatalogRpcResponse(id=request.id, result=result)
