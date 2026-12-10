"""CatalogDaemon RPC handlers for control commands, Console sessions/turns, launches, and interactions."""

from __future__ import annotations

import re
import uuid
from datetime import UTC
from datetime import datetime

from zerg.catalogd.handlers._base import _DaemonHandlerBase
from zerg.catalogd.handlers.validators import _canonical_uuid
from zerg.catalogd.handlers.validators import _is_canonical_uuid
from zerg.catalogd.handlers.validators import _is_string
from zerg.catalogd.handlers.validators import _parse_datetime
from zerg.catalogd.handlers.validators import _validate_control_command_result
from zerg.catalogd.handlers.validators import _validate_interaction_registration
from zerg.catalogd.handlers.validators import _validate_local_launch_outcome_rpc
from zerg.catalogd.handlers.validators import _validate_local_launch_rpc
from zerg.catalogd.handlers.validators import _validate_local_resume_rpc
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import CatalogRpcResponse
from zerg.catalogd.writer_lanes import INTERACTIVE
from zerg.storage_v2.fields import bounded_text


class ControlConsoleHandlersMixin(_DaemonHandlerBase):
    async def _create_directed_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["reply_to_id"] is not None and (type(params["reply_to_id"]) is not int or params["reply_to_id"] <= 0):
            return self._error(request, "invalid_request", "reply_to_id must be a positive integer or null")
        try:
            params["source_session_id"] = str(_canonical_uuid(params["source_session_id"], "source_session_id"))
            params["target_session_id"] = str(_canonical_uuid(params["target_session_id"], "target_session_id"))
            params["text"] = bounded_text(params["text"], "text", 4_000)
            params["client_request_id"] = bounded_text(params["client_request_id"], "client_request_id", 64)
            params["created_at"] = _parse_datetime(params["created_at"], "created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.create_directed_input, lane=INTERACTIVE, **params)
        if result.get("idempotency_conflict"):
            return self._error(request, "conflict", "client_request_id was reused with different content")
        if reason := result.get("invalid"):
            return self._error(request, "invalid_request", "directed input is invalid", details={"reason": reason})
        if missing := result.get("not_found"):
            return self._error(request, "not_found", f"{missing} not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _link_directed_input_receipt(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(params["directed_input_id"]) is not int or params["directed_input_id"] <= 0:
            return self._error(request, "invalid_request", "directed_input_id must be a positive integer")
        try:
            params["input_receipt_id"] = str(_canonical_uuid(params["input_receipt_id"], "input_receipt_id"))
            params["observed_at"] = _parse_datetime(params["observed_at"], "observed_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.link_directed_input_receipt, lane=INTERACTIVE, **params)
        if missing := result.get("not_found"):
            return self._error(request, "not_found", f"{missing} not found for owner")
        if result.get("conflict"):
            return self._error(request, "conflict", "directed input already references another receipt")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_directed_inputs(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if params["direction"] not in {"inbound", "outbound", "all"}:
            return self._error(request, "invalid_request", "direction must be inbound, outbound, or all")
        if type(params["after_id"]) is not int or params["after_id"] < 0:
            return self._error(request, "invalid_request", "after_id must be a non-negative integer")
        if type(params["limit"]) is not int or not 1 <= params["limit"] <= 200:
            return self._error(request, "invalid_request", "limit must be between 1 and 200")
        try:
            params["session_id"] = str(_canonical_uuid(params["session_id"], "session_id"))
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_read_store(self._store.list_directed_inputs, **params)
        if not result.get("found"):
            return self._error(request, "not_found", "session not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_directed_input(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        directed_input_id = request.params["directed_input_id"]
        if type(owner_id) is not int or owner_id <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        if type(directed_input_id) is not int or directed_input_id <= 0:
            return self._error(request, "invalid_request", "directed_input_id must be a positive integer")
        assert self._store is not None
        result = await self._run_read_store(
            self._store.read_directed_input,
            owner_id=owner_id,
            directed_input_id=directed_input_id,
        )
        if not result.get("found"):
            return self._error(request, "not_found", "directed input not found for owner")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_session_runtime(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        from pydantic import ValidationError

        from zerg.services.session_runtime import CATALOG_RUNTIME_APPLY_LIMIT
        from zerg.services.session_runtime import RuntimeEventIngest

        raw_events = request.params["events"]
        if not isinstance(raw_events, list) or not 1 <= len(raw_events) <= CATALOG_RUNTIME_APPLY_LIMIT:
            return self._error(
                request,
                "invalid_request",
                f"events must contain 1 through {CATALOG_RUNTIME_APPLY_LIMIT} rows",
            )

        try:
            events = [RuntimeEventIngest.model_validate(item) for item in raw_events]
        except ValidationError as exc:
            return self._error(
                request,
                "invalid_request",
                "runtime event validation failed",
                details={"error_count": len(exc.errors())},
            )
        assert self._store is not None
        result = await self._run_store(self._store.apply_session_runtime, events=events)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _apply_control_command_result(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        owner_id = request.params["owner_id"]
        device_id = request.params["device_id"]
        message = request.params["message"]
        if type(owner_id) is not int or owner_id < 0:
            return self._error(request, "invalid_request", "owner_id must be a non-negative integer")
        if not _is_string(device_id, maximum=255):
            return self._error(request, "invalid_request", "device_id must contain 1 to 255 characters")
        try:
            normalized_message = _validate_control_command_result(message)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(
            self._store.apply_control_command_result,
            owner_id=owner_id,
            device_id=device_id,
            message=normalized_message,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_control_grant(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        session_id = params["session_id"]
        try:
            parsed = uuid.UUID(session_id) if isinstance(session_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != session_id:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        for field, maximum in (("device_id", 255), ("provider", 64)):
            if not _is_string(params[field], maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must contain 1 to {maximum} characters")
        if params["capability"] not in {"send", "interrupt", "terminate"}:
            return self._error(request, "invalid_request", "capability is not recognized")
        assert self._store is not None
        result = await self._run_read_store(self._store.read_control_grant, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _prepare_control_command(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        for field in ("operation_id", "session_id"):
            value = params[field]
            try:
                parsed = uuid.UUID(value) if isinstance(value, str) else None
            except ValueError:
                parsed = None
            if parsed is None or str(parsed) != value:
                return self._error(request, "invalid_request", f"{field} must be a canonical UUID")
        if type(params["owner_id"]) is not int or params["owner_id"] <= 0:
            return self._error(request, "invalid_request", "owner_id must be a positive integer")
        for field, maximum in (("device_id", 255), ("provider", 64), ("command_type", 64), ("command_id", 96)):
            if not _is_string(params[field], maximum=maximum):
                return self._error(request, "invalid_request", f"{field} must contain 1 to {maximum} characters")
        if params["capability"] not in {"send", "interrupt", "terminate"}:
            return self._error(request, "invalid_request", "capability is not recognized")
        if not isinstance(params["request_payload"], dict):
            return self._error(request, "invalid_request", "request_payload must be an object")
        if type(params["timeout_secs"]) is not int or not 1 <= params["timeout_secs"] <= 300:
            return self._error(request, "invalid_request", "timeout_secs must be an integer from 1 through 300")
        assert self._store is not None
        result = await self._run_store(self._store.prepare_control_command, lane=INTERACTIVE, **params)
        if result.get("reason") == "idempotency_conflict":
            return self._error(request, "conflict", "command_id was reused with different attributes")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_control_operation(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        operation_id = request.params["operation_id"]
        try:
            parsed = uuid.UUID(operation_id) if isinstance(operation_id, str) else None
        except ValueError:
            parsed = None
        if parsed is None or str(parsed) != operation_id:
            return self._error(request, "invalid_request", "operation_id must be a canonical UUID")
        status = request.params["status"]
        if status not in {"succeeded", "failed", "timed_out"}:
            return self._error(request, "invalid_request", "status is not terminal")
        result_payload = request.params["result"]
        error_payload = request.params["error"]
        if result_payload is not None and not isinstance(result_payload, dict):
            return self._error(request, "invalid_request", "result must be an object or null")
        if error_payload is not None and not isinstance(error_payload, dict):
            return self._error(request, "invalid_request", "error must be an object or null")
        assert self._store is not None
        result = await self._run_store(
            self._store.finish_control_operation,
            operation_id=operation_id,
            status=status,
            result=result_payload,
            error=error_payload,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_console_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"session"} or not isinstance(request.params["session"], dict):
            return self._error(request, "invalid_request", "session.console.create.v2 requires session")
        data = dict(request.params["session"])
        required = {"session_id", "thread_id", "owner_id", "provider", "device_id", "cwd", "started_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console session is missing required fields")
        try:
            uuid.UUID(str(data["session_id"]))
            uuid.UUID(str(data["thread_id"]))
            data["started_at"] = _parse_datetime(data["started_at"], "console session.started_at")
        except ValueError:
            return self._error(request, "invalid_request", "console session ids must be UUIDs")
        if type(data["owner_id"]) is not int or data["owner_id"] <= 0:
            return self._error(request, "invalid_request", "console session owner_id must be positive")
        for field in ("provider", "device_id", "cwd"):
            if not _is_string(data[field], maximum=1024):
                return self._error(request, "invalid_request", f"console session {field} is invalid")
        assert self._store is not None
        result = await self._run_store(self._store.create_console_session, data=data)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _create_branch_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"branch"} or not isinstance(request.params["branch"], dict):
            return self._error(request, "invalid_request", "session.branch.create.v2 requires branch")
        data = dict(request.params["branch"])
        required = {
            "parent_session_id",
            "session_id",
            "thread_id",
            "owner_id",
            "message",
            "client_request_id",
            "created_at",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "branch is missing required fields")
        try:
            for field in ("parent_session_id", "session_id", "thread_id"):
                uuid.UUID(str(data[field]))
            data["created_at"] = _parse_datetime(data["created_at"], "branch.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.create_branch_session, data=data))

    async def _create_continuation_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"continuation"} or not isinstance(request.params["continuation"], dict):
            return self._error(request, "invalid_request", "session.continuation.create.v2 requires continuation")
        data = dict(request.params["continuation"])
        required = {
            "parent_session_id",
            "session_id",
            "thread_id",
            "owner_id",
            "target_device_id",
            "target_cwd",
            "message",
            "client_request_id",
            "created_at",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "continuation is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "continuation owner_id must be an integer")
        if not _is_string(data.get("message"), maximum=200_000):
            return self._error(request, "invalid_request", "continuation message is invalid")
        if not _is_string(data.get("client_request_id"), maximum=255):
            return self._error(request, "invalid_request", "continuation client_request_id is invalid")
        for field in ("target_device_id", "target_cwd"):
            if not _is_string(data[field], maximum=1024):
                return self._error(request, "invalid_request", f"continuation {field} is invalid")
        mechanism = str(data.get("mechanism") or "handoff_brief")
        if mechanism not in {"native_fork", "handoff_brief"}:
            return self._error(request, "invalid_request", "continuation mechanism must be native_fork or handoff_brief")
        for field in ("parent_session_id", "session_id", "thread_id"):
            if not _is_canonical_uuid(data[field]):
                return self._error(request, "invalid_request", f"continuation {field} must be a canonical UUID")
        try:
            data["created_at"] = _parse_datetime(data["created_at"], "continuation.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.create_continuation_session, data=data))

    async def _lookup_continuation_session(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"lookup"} or not isinstance(request.params["lookup"], dict):
            return self._error(request, "invalid_request", "session.continuation.lookup.v2 requires lookup")
        data = dict(request.params["lookup"])
        required = {"parent_session_id", "owner_id", "client_request_id", "target_device_id", "message"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "lookup is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "lookup.owner_id must be an integer")
        if not _is_canonical_uuid(data["parent_session_id"]):
            return self._error(request, "invalid_request", "lookup.parent_session_id must be a canonical UUID")
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id, result=await self._run_read_store(self._store.lookup_continuation_by_request_id, data=data)
        )

    async def _fallback_continuation_to_brief(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"fallback"} or not isinstance(request.params["fallback"], dict):
            return self._error(request, "invalid_request", "session.continuation.fallback_brief.v2 requires fallback")
        data = dict(request.params["fallback"])
        required = {"session_id", "owner_id", "message", "provider_prompt_prefix", "client_request_id", "created_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "fallback is missing required fields")
        if not isinstance(data.get("owner_id"), int) or isinstance(data.get("owner_id"), bool):
            return self._error(request, "invalid_request", "fallback.owner_id must be an integer")
        if not _is_canonical_uuid(data["session_id"]):
            return self._error(request, "invalid_request", "fallback.session_id must be a canonical UUID")
        try:
            data["created_at"] = _parse_datetime(data["created_at"], "fallback.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.fallback_continuation_to_brief, data=data))

    async def _enqueue_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"turn"} or not isinstance(request.params["turn"], dict):
            return self._error(request, "invalid_request", "session.console.turn.enqueue.v2 requires turn")
        data = dict(request.params["turn"])
        required = {"session_id", "owner_id", "message", "client_request_id", "created_at"}
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console turn is missing required fields")
        if "model" in data and data["model"] is not None and (not isinstance(data["model"], str) or len(data["model"]) > 255):
            return self._error(request, "invalid_request", "console turn model must be a string of at most 255 characters or null")
        if data.get("intent", "auto") not in {"auto", "follow_up"}:
            return self._error(request, "invalid_request", "console turn intent must be auto or follow_up")
        try:
            uuid.UUID(str(data["session_id"]))
            data["created_at"] = _parse_datetime(data["created_at"], "console turn.created_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id, result=await self._run_store(self._store.enqueue_console_turn, lane=INTERACTIVE, data=data)
        )

    async def _read_current_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if not request.params.get("session_id") or request.params.get("owner_id") is None:
            return self._error(request, "invalid_request", "session.console.turn.current.v2 requires session_id and owner_id")
        try:
            uuid.UUID(str(request.params["session_id"]))
            owner_id = int(request.params["owner_id"])
        except (TypeError, ValueError):
            return self._error(request, "invalid_request", "console turn current identity is invalid")
        if owner_id <= 0:
            return self._error(request, "invalid_request", "console turn current owner_id must be positive")
        assert self._store is not None
        # A pure read, so it runs on a read lane. On the writer queue a send's
        # "is a turn running?" check waited behind every heartbeat, raw commit
        # and maintenance pass, and a slow writer (5-300 s after a restart)
        # turned each send into a timeout the user had to retry by hand.
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_read_store(
                self._store.read_current_console_turn,
                session_id=str(request.params["session_id"]),
                owner_id=owner_id,
            ),
        )

    async def _list_starting_console_turns_for_device(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            owner_id = int(request.params["owner_id"])
        except (TypeError, ValueError):
            return self._error(request, "invalid_request", "console turn owner_id is invalid")
        device_id = request.params["device_id"]
        if owner_id <= 0 or not _is_string(device_id, maximum=255):
            return self._error(request, "invalid_request", "console turn device identity is invalid")
        assert self._store is not None
        return CatalogRpcResponse(
            id=request.id,
            result=await self._run_read_store(
                self._store.list_starting_console_turns_for_device,
                owner_id=owner_id,
                device_id=str(device_id),
            ),
        )

    async def _update_console_turn(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if set(request.params) != {"turn"} or not isinstance(request.params["turn"], dict):
            return self._error(request, "invalid_request", "session.console.turn.update.v2 requires turn")
        data = dict(request.params["turn"])
        required = {
            "run_id",
            "state",
            "updated_at",
            "owner_id",
            "session_id",
            "thread_id",
            "provider",
            "device_id",
        }
        if not required.issubset(data):
            return self._error(request, "invalid_request", "console turn update is missing required fields")
        try:
            data["owner_id"] = int(data["owner_id"])
            if data.get("turn_id") is not None:
                uuid.UUID(str(data["turn_id"]))
            uuid.UUID(str(data["session_id"]))
            uuid.UUID(str(data["thread_id"]))
            uuid.UUID(str(data["run_id"]))
            data["updated_at"] = _parse_datetime(data["updated_at"], "console turn.updated_at")
        except (TypeError, ValueError) as exc:
            return self._error(request, "invalid_request", str(exc))
        if data["owner_id"] <= 0:
            return self._error(request, "invalid_request", "console turn owner_id must be positive")
        for field, maximum in (("provider", 64), ("device_id", 255)):
            if not _is_string(data[field], maximum=maximum):
                return self._error(request, "invalid_request", f"console turn {field} is invalid")
        if data["state"] not in {"starting", "active", "completed", "failed", "cancelled"}:
            return self._error(request, "invalid_request", "console turn state is invalid")
        if data.get("expected_state") is not None and data["expected_state"] not in {
            "starting",
            "active",
            "draining",
        }:
            return self._error(request, "invalid_request", "console turn expected_state is invalid")
        if data.get("error_code") is not None and (
            not isinstance(data["error_code"], str) or not data["error_code"].strip() or len(data["error_code"]) > 64
        ):
            return self._error(request, "invalid_request", "console turn error_code is invalid")
        assert self._store is not None
        return CatalogRpcResponse(id=request.id, result=await self._run_store(self._store.update_console_turn, data=data))

    async def _create_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            launch = _validate_local_launch_rpc(request.params["launch"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.create_local_launch, launch=launch)
        conflict = str(result.get("conflict") or "").strip()
        if conflict:
            message = str(result.get("message") or conflict).strip()
            return self._error(request, "conflict", message, details={"reason": conflict})
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "local launch identity was reused with different attributes")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resume_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            resume = _validate_local_resume_rpc(request.params["resume"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.resume_local_launch, resume=resume)
        conflict = str(result.get("conflict") or "").strip()
        if conflict:
            message = str(result.get("message") or conflict).strip()
            return self._error(request, "conflict", message, details={"reason": conflict})
        return CatalogRpcResponse(id=request.id, result=result)

    async def _finish_local_launch(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            outcome = _validate_local_launch_outcome_rpc(request.params["outcome"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.finish_local_launch, outcome=outcome)
        if result.get("found") is not True:
            return self._error(request, "not_found", "local launch was not found")
        if result.get("idempotency_conflict") is True:
            return self._error(request, "conflict", "local launch outcome conflicts with durable launch state")
        return CatalogRpcResponse(id=request.id, result=result)

    async def _register_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        try:
            interaction = _validate_interaction_registration(request.params["interaction"])
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.register_interaction, interaction=interaction)
        if result.get("found_session") is not True:
            return self._error(
                request,
                "conflict",
                "interaction session was not found",
                details={"reason": "session_not_found"},
            )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _list_interactions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        session_id = request.params["session_id"]
        status_value = request.params["status"]
        limit = request.params["limit"]
        if not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if status_value is not None and status_value not in {"pending", "resolved", "rejected", "failed", "expired"}:
            return self._error(request, "invalid_request", "status is not recognized")
        if type(limit) is not int or not 1 <= limit <= 20:
            return self._error(request, "invalid_request", "limit must be an integer from 1 through 20")
        assert self._store is not None
        await self._run_store(self._store.expire_due_interactions, now=datetime.now(UTC), session_id=session_id)
        result = await self._run_store(
            self._store.list_interactions,
            session_id=session_id,
            status=status_value,
            limit=limit,
        )
        return CatalogRpcResponse(id=request.id, result=result)

    async def _resolve_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "session_id and interaction_id must be canonical UUIDs")
        if params["status"] not in {"resolved", "rejected", "failed", "expired"}:
            return self._error(request, "invalid_request", "status must be terminal")
        if not isinstance(params["response_payload"], dict):
            return self._error(request, "invalid_request", "response_payload must be an object")
        if len(str(params["response_payload"]).encode("utf-8")) > 512 * 1024:
            return self._error(request, "invalid_request", "response_payload is too large")
        if params["response_text"] is not None and (
            not isinstance(params["response_text"], str) or len(params["response_text"].encode("utf-8")) > 64 * 1024
        ):
            return self._error(request, "invalid_request", "response_text must be null or at most 64 KiB")
        try:
            params["resolved_at"] = _parse_datetime(params["resolved_at"], "resolved_at")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.resolve_interaction, lane=INTERACTIVE, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _expire_due_interactions(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        if "now" not in request.params or set(request.params) - {"now", "session_id", "dry_run"}:
            return self._error(request, "invalid_request", "interaction.expire_due.v2 requires now and optional session_id, dry_run")
        session_id = request.params.get("session_id")
        dry_run = request.params.get("dry_run", False)
        if session_id is not None and not _is_canonical_uuid(session_id):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(dry_run) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        try:
            now = _parse_datetime(request.params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.expire_due_interactions, now=now, session_id=session_id, dry_run=dry_run)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_cursor_activity(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "session_id must be a canonical UUID and dry_run a boolean")
        try:
            for field in ("expected_started_at", "source_started_at", "expected_last_activity_at", "source_last_activity_at", "now"):
                params[field] = _parse_datetime(params[field], field)
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.repair_cursor_activity, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_expire_interaction(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]) or not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "session_id and interaction_id must be canonical UUIDs")
        for field in ("expected_source", "expected_reply_transport"):
            if not _is_string(params[field], maximum=64):
                return self._error(request, "invalid_request", f"{field} must be a non-empty string")
        if type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        try:
            params["expected_updated_at"] = _parse_datetime(params["expected_updated_at"], "expected_updated_at")
            params["now"] = _parse_datetime(params["now"], "now")
        except ValueError as exc:
            return self._error(request, "invalid_request", str(exc))
        assert self._store is not None
        result = await self._run_store(self._store.repair_expire_interaction, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _repair_codex_launch_visibility(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if type(params["dry_run"]) is not bool:
            return self._error(request, "invalid_request", "dry_run must be a boolean")
        fingerprint = params["expected_fingerprint"]
        if params["dry_run"]:
            if fingerprint is not None:
                return self._error(request, "invalid_request", "dry-run must not include expected_fingerprint")
        elif not isinstance(fingerprint, str) or re.fullmatch(r"[0-9a-f]{64}", fingerprint) is None:
            return self._error(request, "invalid_request", "apply requires the fingerprint from dry-run")
        assert self._store is not None
        result = await self._run_store(self._store.repair_codex_launch_visibility, **params)
        return CatalogRpcResponse(id=request.id, result=result)

    async def _read_interaction_decision(self, request: CatalogRpcRequest) -> CatalogRpcResponse:
        params = dict(request.params)
        if not _is_canonical_uuid(params["session_id"]):
            return self._error(request, "invalid_request", "session_id must be a canonical UUID")
        if (params["interaction_id"] is None) == (params["request_key"] is None):
            return self._error(request, "invalid_request", "provide exactly one interaction_id or request_key")
        if params["interaction_id"] is not None and not _is_canonical_uuid(params["interaction_id"]):
            return self._error(request, "invalid_request", "interaction_id must be a canonical UUID")
        if params["request_key"] is not None and not _is_string(params["request_key"], maximum=255):
            return self._error(request, "invalid_request", "request_key must contain 1 to 255 characters")
        assert self._store is not None
        await self._run_store(self._store.expire_due_interactions, now=datetime.now(UTC), session_id=params["session_id"])
        result = await self._run_read_store(self._store.read_interaction_decision, **params)
        return CatalogRpcResponse(id=request.id, result=result)
