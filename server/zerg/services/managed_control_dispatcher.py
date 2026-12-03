"""Managed-session control dispatch through the Machine Agent channel."""

from __future__ import annotations

import logging
from dataclasses import dataclass
from typing import Any
from typing import Mapping
from uuid import NAMESPACE_URL
from uuid import uuid4
from uuid import uuid5

from sqlalchemy.orm import Session

import zerg.database as database_module
from zerg.models.agents import AgentSession
from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.provider_contract.managed_provider_contracts import machine_control_capability_for_command
from zerg.services.catalog_write_retry import retry_catalog_write
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.send_command_identity import RECEIPT_RECORDED_COMMANDS
from zerg.services.send_command_identity import managed_control_command_id

logger = logging.getLogger(__name__)

MANAGED_CONTROL_COMMAND_INTERRUPT = "session.interrupt"
MANAGED_CONTROL_COMMAND_SEND_TEXT = "session.send_text"
MANAGED_CONTROL_COMMAND_STEER_TEXT = "session.steer_text"
MANAGED_CONTROL_COMMAND_ANSWER_PAUSE = "session.answer_pause"
MANAGED_CONTROL_COMMAND_TERMINATE = "session.terminate"
MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL = "engine_channel"
MANAGED_CONTROL_TRANSPORT_NONE = "none"
MANAGED_CONTROL_UNAVAILABLE_ERROR = "Managed control channel is not connected or does not advertise this capability"

# Commands whose one record is the caller's input receipt. They check the lease
# and carry its grant but write no control operation; the engine's durable
# command receipt fences a reused command id. Every other controlled command
# reserves and finishes an operation row in catalogd.
# A reply that arrives after the dispatcher stopped waiting still settles the
# receipt: catalogd finds it from the command id (send_command_identity).
_RECEIPT_RECORDED_COMMANDS = RECEIPT_RECORDED_COMMANDS


# Why a dispatch failed, as structure rather than prose.
#
# Callers deciding whether to retry must not parse `error`. Wording changes,
# providers phrase rejections differently, and a missed match consumes a user's
# message. "transport" means nothing received the command; "rejected" means
# something did and refused it; "precondition" means we never got as far as
# sending.
# Stable namespace so one command_id always yields the same operation id.
_CONTROL_OPERATION_NAMESPACE = uuid5(NAMESPACE_URL, "https://longhouse.ai/managed-control/operation")

DISPATCH_FAILURE_TRANSPORT = "transport"
DISPATCH_FAILURE_REJECTED = "rejected"
DISPATCH_FAILURE_PRECONDITION = "precondition"


@dataclass(frozen=True)
class ManagedControlDispatchResult:
    ok: bool
    transport: str
    data: Mapping[str, Any] | None = None
    error: str | None = None
    # None when ok. See DISPATCH_FAILURE_* above.
    failure_kind: str | None = None
    # For precondition failures, catalogd's machine-readable reason
    # (control_unavailable, idempotency_conflict, operation_finished, ...).
    failure_reason: str | None = None
    # The engine command id the Machine Agent answered. A send whose row was
    # not written yet names it later in a second result for this id.
    command_id: str | None = None


@dataclass(frozen=True)
class ManagedControlFinishResult:
    """Whether the catalog has a durable terminal receipt for the command."""

    durable: bool
    error: str | None = None


def _session_device_id(session: AgentSession | None) -> str | None:
    device_id = str(getattr(session, "device_id", "") or "").strip()
    return device_id or None


def _session_uses_engine_control(
    session: AgentSession,
    *,
    owner_id: int | None,
    command_type: str | None,
) -> bool:
    if owner_id is None or command_type is None:
        return False
    provider = str(getattr(session, "provider", "") or "").strip().lower()
    contract = contract_for_provider(provider)
    if contract is None:
        return False
    # Minimal non-ORM fixtures may still provide a transport for dispatcher
    # unit tests. Real AgentSession rows derive transport from the provider
    # contract and machine-control capability.
    transport = ""
    if not isinstance(session, AgentSession):
        transport = str(getattr(session, "managed_transport", "") or "").strip()
    if transport and (contract.managed_transport is None or transport != contract.managed_transport.value):
        return False
    capability = machine_control_capability_for_command(provider, command_type)
    device_id = _session_device_id(session)
    if capability is None or device_id is None:
        return False
    registry = get_machine_control_channel_registry()
    if registry.supports(owner_id=owner_id, device_id=device_id, capability=capability):
        return True
    info = registry.info(owner_id=owner_id, device_id=device_id)
    advertised = sorted(item for item in (info.supports if info else ()) if item.startswith(f"{provider}."))
    logger.info(
        "Managed control %s unavailable for session %s: machine %s %s %s (it advertises %s)",
        command_type,
        getattr(session, "id", None),
        device_id,
        "is not connected" if info is None else "does not advertise",
        capability,
        advertised,
    )
    return False


def select_managed_control_transport(
    session: AgentSession | None,
    *,
    owner_id: int | None = None,
    command_type: str | None = None,
) -> str | None:
    """Return the explicit control transport for a managed session.

    Managed-session live control is delivered only through the Machine Agent
    engine channel.
    """

    if session is None:
        return None
    if _session_uses_engine_control(session, owner_id=owner_id, command_type=command_type):
        return MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL
    return None


def _engine_command_id(
    *,
    session: AgentSession,
    command_type: str | None,
    request_id: str | None,
    run_id: str | None,
) -> str | None:
    seed = str(request_id or run_id or "").strip()
    command = str(command_type or "").strip()
    if not seed or not command:
        seed = uuid4().hex
    if not command:
        return None
    return managed_control_command_id(str(getattr(session, "id")), command, seed)


async def _read_catalog_managed_control_grant(
    *,
    session: AgentSession,
    command_type: str,
    capability: str,
) -> tuple[Mapping[str, Any] | None, str | None]:
    """Validate the lease and return its grant without writing an operation."""

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    device_id = _session_device_id(session)
    if catalogd is None or device_id is None:
        return None, "control_unavailable"
    try:
        result = await catalogd.call(
            "control.grant.read.v2",
            {
                "session_id": str(getattr(session, "id")),
                "device_id": device_id,
                "provider": str(getattr(session, "provider", "") or "").strip().lower() or "unknown",
                "capability": capability,
            },
            timeout_seconds=1.0,
        )
    except Exception:
        logger.warning("Failed to read the managed-control grant for session %s", getattr(session, "id", None), exc_info=True)
        return None, "control_unavailable"
    grant = _normalize_catalog_control_grant(result.get("grant"))
    if result.get("allowed") is not True or grant is None:
        reason = str(result.get("reason") or "control_unavailable")
        logger.info("Managed control %s refused for session %s: %s", command_type, getattr(session, "id", None), reason)
        return None, reason
    return grant, None


async def _prepare_catalog_managed_control_operation(
    *,
    owner_id: int,
    session: AgentSession,
    command_type: str,
    command_id: str,
    capability: str,
    payload: Mapping[str, Any],
    timeout_secs: int,
) -> tuple[tuple[str, Mapping[str, Any]] | None, str | None]:
    """Atomically validate the lease and reserve the command in catalogd."""

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    device_id = _session_device_id(session)
    if catalogd is None or device_id is None:
        return None, "control_unavailable"
    # Deterministic per command, not per attempt. catalogd treats a known
    # command_id arriving with a *new* operation id as an idempotency conflict,
    # so a fresh uuid here made every retry of a stable command self-conflict
    # and burn its attempt budget without ever reaching the engine.
    operation_id = str(uuid5(_CONTROL_OPERATION_NAMESPACE, command_id))
    try:
        result = await catalogd.call(
            "control.command.prepare.v2",
            {
                "operation_id": operation_id,
                "owner_id": owner_id,
                "session_id": str(getattr(session, "id")),
                "device_id": device_id,
                "provider": str(getattr(session, "provider", "") or "").strip().lower() or "unknown",
                "command_type": command_type,
                "command_id": command_id,
                "capability": capability,
                "request_payload": {
                    "session_id": str(getattr(session, "id")),
                    "payload": dict(payload or {}),
                },
                "timeout_secs": timeout_secs,
            },
            timeout_seconds=1.0,
        )
    except Exception:
        logger.warning("Failed to prepare catalog managed-control operation %s", command_id, exc_info=True)
        # catalogd itself was unreachable. That is a transient condition, and
        # returning a bare None here would break the caller's two-value unpack.
        return None, "control_unavailable"
    grant = _normalize_catalog_control_grant(result.get("grant"))
    prepared_operation_id = result.get("operation_id")
    if result.get("allowed") is not True or grant is None or not prepared_operation_id:
        reason = str(result.get("reason") or "control_unavailable")
        logger.info("Managed control %s refused for session %s: %s", command_type, getattr(session, "id", None), reason)
        return None, reason
    return (str(prepared_operation_id), grant), None


def _normalize_catalog_control_grant(raw: object) -> dict[str, Any] | None:
    """Normalize pre-4.3 replay rows without inventing adapter identity."""

    if not isinstance(raw, Mapping):
        return None
    connection_id = raw.get("connection_id")
    catalog_connection_id = raw.get("catalog_connection_id")
    identity_source = str(raw.get("identity_source") or "").strip()
    if catalog_connection_id is None and isinstance(connection_id, int):
        catalog_connection_id = connection_id
        identity_source = "legacy_synthetic"
    if not isinstance(catalog_connection_id, int) or catalog_connection_id <= 0:
        return None
    if not isinstance(connection_id, (int, str)) or not str(connection_id).strip():
        return None
    run_id = str(raw.get("run_id") or "").strip()
    lease_generation = str(raw.get("lease_generation") or "").strip()
    if not run_id or not lease_generation:
        return None
    if identity_source not in {"adapter_bound", "legacy_synthetic"}:
        return None
    return {
        "catalog_connection_id": catalog_connection_id,
        "connection_id": connection_id,
        "run_id": run_id,
        "lease_generation": lease_generation,
        "identity_source": identity_source,
    }


async def _finish_live_managed_control_operation(
    *,
    operation_id: str | None,
    status: str,
    result: Mapping[str, Any] | None = None,
    error: Mapping[str, Any] | None = None,
) -> ManagedControlFinishResult:
    if not operation_id or not database_module.live_store_configured():
        return ManagedControlFinishResult(durable=True)
    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalogd = get_catalogd_client()
    if catalogd is None:
        logger.warning("Catalogd is unavailable while finishing managed-control operation %s", operation_id)
        return ManagedControlFinishResult(
            durable=False,
            error="catalogd is unavailable while recording the managed-control result",
        )
    try:
        response = await catalogd.call(
            "control.operation.finish.v2",
            {
                "operation_id": operation_id,
                "status": status,
                "result": dict(result) if result is not None else None,
                "error": dict(error) if error is not None else None,
            },
            timeout_seconds=1.0,
        )
    except Exception:
        logger.warning("Failed to finish catalog managed-control operation %s", operation_id, exc_info=True)
        return ManagedControlFinishResult(
            durable=False,
            error="catalogd failed while recording the managed-control result",
        )
    if not isinstance(response, Mapping) or response.get("found") is not True:
        logger.warning("Catalogd did not find managed-control operation %s while finishing", operation_id)
        return ManagedControlFinishResult(
            durable=False,
            error="catalogd did not confirm the managed-control receipt",
        )
    return ManagedControlFinishResult(durable=True)


async def _record_engine_reply(
    *,
    operation_id: str | None,
    status: str,
    result: Mapping[str, Any] | None = None,
    error: Mapping[str, Any] | None = None,
) -> None:
    """Record the engine's answer; a slow catalog writes it late, never loses it.

    The engine reply is the outcome. Turning a missed 1 s write into
    "indeterminate" reported a delivered send as unknown (david010,
    2026-12-03), so the finish is retried in the background instead.
    """

    finish = await _finish_live_managed_control_operation(
        operation_id=operation_id,
        status=status,
        result=result,
        error=error,
    )
    if finish.durable:
        return

    async def write() -> bool:
        retried = await _finish_live_managed_control_operation(
            operation_id=operation_id,
            status=status,
            result=result,
            error=error,
        )
        return retried.durable

    retry_catalog_write(f"control.operation.finish:{operation_id}", write)


async def dispatch_managed_control_command(
    *,
    db: Session,
    owner_id: int,
    session: AgentSession,
    timeout_secs: int,
    command_type: str | None = None,
    payload: Mapping[str, Any] | None = None,
    request_id: str | None = None,
    run_id: str | None = None,
) -> ManagedControlDispatchResult:
    """Dispatch one managed-control command through the Machine Agent channel."""
    dispatch_payload = dict(payload or {})
    controlled_actions = {
        MANAGED_CONTROL_COMMAND_SEND_TEXT,
        MANAGED_CONTROL_COMMAND_STEER_TEXT,
        MANAGED_CONTROL_COMMAND_ANSWER_PAUSE,
        MANAGED_CONTROL_COMMAND_INTERRUPT,
        MANAGED_CONTROL_COMMAND_TERMINATE,
    }
    action = None
    if command_type in controlled_actions:
        action = {
            MANAGED_CONTROL_COMMAND_SEND_TEXT: "send",
            MANAGED_CONTROL_COMMAND_STEER_TEXT: "send",
            MANAGED_CONTROL_COMMAND_ANSWER_PAUSE: "send",
            MANAGED_CONTROL_COMMAND_INTERRUPT: "interrupt",
            MANAGED_CONTROL_COMMAND_TERMINATE: "terminate",
        }[command_type]

    transport = select_managed_control_transport(session, owner_id=owner_id, command_type=command_type)
    if transport == MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL:
        command_id = _engine_command_id(
            session=session,
            command_type=command_type,
            request_id=request_id,
            run_id=run_id,
        )
        prepared_operation_id = None
        if action is not None and command_type is not None and command_id is not None:
            grant: Mapping[str, Any] | None
            if command_type in _RECEIPT_RECORDED_COMMANDS:
                grant, refusal = await _read_catalog_managed_control_grant(
                    session=session,
                    command_type=command_type,
                    capability=action,
                )
            else:
                prepared, refusal = await _prepare_catalog_managed_control_operation(
                    owner_id=owner_id,
                    session=session,
                    command_type=command_type,
                    command_id=command_id,
                    capability=action,
                    payload={
                        "provider": str(getattr(session, "provider", "") or "").strip().lower(),
                        **dispatch_payload,
                    },
                    timeout_secs=timeout_secs,
                )
                prepared_operation_id, grant = prepared if prepared is not None else (None, None)
            if grant is None:
                return ManagedControlDispatchResult(
                    ok=False,
                    transport=MANAGED_CONTROL_TRANSPORT_NONE,
                    error=MANAGED_CONTROL_UNAVAILABLE_ERROR,
                    failure_kind=DISPATCH_FAILURE_PRECONDITION,
                    failure_reason=refusal,
                )
            run_id = str(grant["run_id"])
            dispatch_payload["longhouse_control_grant"] = {
                "connection_id": grant["connection_id"],
                "catalog_connection_id": int(grant["catalog_connection_id"]),
                "run_id": run_id,
                "lease_generation": str(grant["lease_generation"]),
                "identity_source": str(grant["identity_source"]),
            }
        return await _dispatch_engine_channel(
            owner_id=owner_id,
            session=session,
            command_type=command_type,
            payload=dispatch_payload,
            timeout_secs=timeout_secs,
            command_id=command_id,
            prepared_operation_id=prepared_operation_id,
        )
    return ManagedControlDispatchResult(
        ok=False,
        transport=MANAGED_CONTROL_TRANSPORT_NONE,
        error=MANAGED_CONTROL_UNAVAILABLE_ERROR,
        failure_kind=DISPATCH_FAILURE_PRECONDITION,
        # No managed transport is available at all. That is exactly the
        # disconnected-channel case the durability work exists for, so it must
        # classify as retryable rather than consume the message.
        failure_reason="control_unavailable",
    )


def _engine_error_message(error: Any, default_message: str) -> tuple[str | None, str]:
    if isinstance(error, Mapping):
        code = str(error.get("code") or "").strip() or None
        message = str(error.get("message") or "").strip() or default_message
        return code, message
    if error:
        return None, str(error)
    return None, default_message


def _engine_command_result_data(message: Mapping[str, Any]) -> Mapping[str, Any] | None:
    result = message.get("result", {})
    if not isinstance(result, Mapping):
        return None
    data = dict(result)
    if "exit_code" not in data:
        return None
    data.setdefault("stdout", "")
    data.setdefault("stderr", "")
    return data


async def _dispatch_engine_channel(
    *,
    owner_id: int,
    session: AgentSession,
    command_type: str | None,
    payload: Mapping[str, Any] | None,
    timeout_secs: int,
    command_id: str | None = None,
    prepared_operation_id: str | None = None,
) -> ManagedControlDispatchResult:
    if command_type is None:
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error="Managed control command is missing command_type",
        )
    device_id = _session_device_id(session)
    if device_id is None:
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error="Managed local session is missing device_id",
        )

    payload_with_provider = {
        "provider": str(getattr(session, "provider", "") or "").strip().lower(),
        **dict(payload or {}),
    }
    live_operation_id = prepared_operation_id

    control = get_machine_control_channel_registry()
    response = await control.send_command(
        owner_id=owner_id,
        device_id=device_id,
        session_id=str(getattr(session, "id")),
        command_type=command_type,
        payload=payload_with_provider,
        timeout_secs=timeout_secs,
        command_id=command_id,
    )
    if not response.transport_ok and response.delivery_certainty == "not_sent":
        # A send exception is proven to have happened before delivery. Retry
        # once with the catalog's existing identity; never mint a second
        # command id for the same user operation. A persistent not-sent result
        # is terminally recorded instead of waiting for the lease reaper.
        response = await control.send_command(
            owner_id=owner_id,
            device_id=device_id,
            session_id=str(getattr(session, "id")),
            command_type=command_type,
            payload=payload_with_provider,
            timeout_secs=timeout_secs,
            command_id=command_id,
        )
    if not response.transport_ok:
        delivery_certainty = response.delivery_certainty or "ambiguous"
        if delivery_certainty == "not_sent":
            message = response.error or "Machine Agent control command was not sent"
            failure_reason = "not_sent"
            await _finish_live_managed_control_operation(
                operation_id=live_operation_id,
                status="failed",
                error={
                    "code": "machine_control_not_sent",
                    "message": message,
                },
            )
        else:
            # Leave the outcome unknown: an operation stays running, and a
            # send's receipt records delivery_unknown, which a same-id replay
            # never re-dispatches. The engine may have accepted the frame
            # before the response was lost.
            message = (
                "Machine Agent control command outcome is indeterminate; it was not replayed: "
                f"{response.error or 'the control response was lost'}"
            )
            failure_reason = "indeterminate"
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=message,
            failure_kind=DISPATCH_FAILURE_TRANSPORT,
            failure_reason=failure_reason,
        )

    message = response.message or {}
    if message.get("ok") is True:
        data = _engine_command_result_data(message)
        if data is None:
            return ManagedControlDispatchResult(
                ok=False,
                transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
                error=("Machine Agent control command was accepted but returned a malformed result; outcome is indeterminate"),
                failure_kind=DISPATCH_FAILURE_TRANSPORT,
                failure_reason="indeterminate",
            )
        await _record_engine_reply(
            operation_id=live_operation_id,
            status="succeeded",
            result=data,
        )
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            data=data,
            command_id=command_id,
        )

    code, error = _engine_error_message(message.get("error"), "Machine Agent control command failed")
    if code == "command_indeterminate":
        # The durable receipt fence accepted the command, but the provider
        # outcome was not recorded. Keep the operation open for reconciliation;
        # treating this as a provider failure would make a same-ID retry look
        # like a new side effect.
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=error,
            failure_kind=DISPATCH_FAILURE_TRANSPORT,
            failure_reason="indeterminate",
        )
    await _record_engine_reply(
        operation_id=live_operation_id,
        status="failed",
        error={
            "code": code or "machine_control_operation_failed",
            "message": error,
        },
    )
    if code == "session_not_attached":
        # The engine reached the launcher's authenticated socket, but the OMP
        # extension channel was disconnected before the provider saw the
        # command. Keep the user receipt retryable; this is not a provider
        # rejection and must not become a terminal failed input.
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=error,
            failure_kind=DISPATCH_FAILURE_PRECONDITION,
            failure_reason="control_unavailable",
        )
    if code in {"turn_active", "input_not_claimed"}:
        # The provider adapter refused or atomically withdrew a turn start before
        # anything reached the model (e.g., turn started after boundary check,
        # or local user typing held off an idle wake). Return the durable
        # receipt to the queue for the boundary drain.
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=error,
            failure_kind=DISPATCH_FAILURE_PRECONDITION,
            failure_reason=code,
        )
    if code == "question_not_answerable":
        # The provider's question closed (answered in its terminal) or the
        # adapter that could answer it is gone: final, never retryable.
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=error,
            failure_kind=DISPATCH_FAILURE_PRECONDITION,
            failure_reason=code,
        )
    if code == "delivery_unknown":
        return ManagedControlDispatchResult(
            ok=False,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            error=error,
            failure_reason="indeterminate",
        )
    if code == "turn_ended":
        return ManagedControlDispatchResult(
            ok=True,
            transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
            data={
                "exit_code": 2,
                "stdout": "",
                "stderr": f"error_code: turn_ended\nerror_detail: {error}",
            },
        )

    return ManagedControlDispatchResult(
        ok=True,
        transport=MANAGED_CONTROL_TRANSPORT_ENGINE_CHANNEL,
        data={
            "exit_code": 1,
            "stdout": "",
            "stderr": error,
        },
    )
