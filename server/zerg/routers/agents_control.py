"""Machine Agent control WebSocket."""

from __future__ import annotations

import asyncio
import contextlib
import json
import logging
from dataclasses import dataclass
from datetime import datetime
from typing import Any
from typing import Mapping

from fastapi import APIRouter
from fastapi import Response
from fastapi import WebSocket
from fastapi import WebSocketDisconnect

from zerg.catalogd.client import CatalogRemoteError
from zerg.catalogd.client import CatalogUnavailable
from zerg.config import get_settings
from zerg.database import reset_test_worker_id
from zerg.database import set_test_worker_id
from zerg.dependencies.agents_auth import _validate_device_token_for_request
from zerg.models.device_token import DeviceToken
from zerg.services.catalogd_supervisor import get_catalogd_client
from zerg.services.console_turns import reconcile_starting_console_turns_for_device
from zerg.services.machine_control_channel import CLOSE_DEVICE_TAKEN
from zerg.services.machine_control_channel import get_machine_control_channel_registry
from zerg.services.runtime_admission import runtime_admission
from zerg.services.session_chat_impl import _resolve_agents_owner_id
from zerg.services.session_files import decode_block

logger = logging.getLogger(__name__)

router = APIRouter(prefix="/agents/control", tags=["agents"])

# The engine heartbeats every 10 s (engine/src/control_channel/mod.rs
# HEARTBEAT_INTERVAL_SECS). 35 s is 3.5 missed heartbeats: enough slack for a
# slow network or a busy engine, and short enough that a laptop that sleeps
# without closing its socket reads offline on every surface within ~35 s,
# because dropping the socket unregisters it and wakes the machines stream.
# live_catalog_timeline._host_facts judges a session's host offline from
# machine_heartbeat staleness on its own clock, so the two can disagree
# briefly; they are not unified.
CONTROL_HEARTBEAT_TIMEOUT_SECS = 35
CONTROL_HELLO_TIMEOUT_SECS = 10
CONSOLE_RECONCILE_INTERVAL_SECS = 15
# Bounded per-connection preview queue: ephemeral `progress_signal` batches
# drop silently on overflow so live streaming can never stall heartbeats or
# command results on the control socket.
CONTROL_LIVE_PREVIEW_QUEUE_MAX = 64
CONTROL_LIVE_PREVIEW_MAX_EVENTS_PER_FRAME = 64


# Only the lossy WebSocket preview lane can defer a checkpoint. HTTP
# acknowledgements, machine commands and the transcript use separate paths.
_PREVIEW_CHECKPOINT_SECONDS = 0.25


@dataclass(frozen=True, slots=True)
class _ReplySnapshot:
    identity: tuple
    seq: int
    observed_at: datetime
    text: str

    def extends(self, previous: "_ReplySnapshot") -> bool:
        return (
            self.identity == previous.identity
            and self.seq > previous.seq
            and self.observed_at >= previous.observed_at
            and self.text.startswith(previous.text)
        )


def _reply_snapshot(batch) -> _ReplySnapshot | None:
    """Return a single growing reply's identity and ordering, or a write barrier."""
    from zerg.services.session_live_previews import PREVIEW_KIND_REPLY
    from zerg.services.session_live_previews import live_preview_candidate_from_runtime_event
    from zerg.services.session_runtime import _is_bridge_transcript_event

    last = None
    for event in batch.events:
        payload = event.payload
        if (
            not _is_bridge_transcript_event(event)
            or payload.get("progress_kind") not in ("bridge_live_transcript_delta", "claude_print_stream", "cursor_print_stream")
            or not isinstance(payload.get("live_text"), str)
            or not isinstance(payload.get("item_id"), str)
            or not payload["item_id"].strip()
            or event.tool_name
            or payload.get("item_completed")
            or payload.get("turn_completed")
            or payload.get("completed")
        ):
            return None
        candidate = live_preview_candidate_from_runtime_event(event, observation_id=event.dedupe_key)
        if candidate is None or candidate.effective_kind != PREVIEW_KIND_REPLY or candidate.text_is_delta or candidate.seq is None:
            return None
        identity = (
            event.device_id,
            event.provider,
            event.runtime_key,
            event.run_id,
            event.thread_id,
            event.source,
            candidate.session_id,
            candidate.turn_key,
            payload.get("turn_id"),
            payload["item_id"],
        )
        current = _ReplySnapshot(identity, candidate.seq, candidate.preview_observed_at, candidate.preview_text)
        if last is not None and not current.extends(last):
            return None
        last = current
    return last


async def _consume_control_live_previews(
    *,
    queue: asyncio.Queue[list[dict[str, Any]]],
    token: DeviceToken | None,
    device_id: str,
) -> None:
    from zerg.routers.runtime import RuntimeEventBatchIngest
    from zerg.routers.runtime import apply_runtime_observation_batch
    from zerg.routers.runtime import observe_runtime_events
    from zerg.services.io_ledger import record_coalesced_preview

    async def checkpoint(payload: RuntimeEventBatchIngest) -> None:
        try:
            await apply_runtime_observation_batch(payload, Response(), None, token, observed=True)
        except Exception:  # noqa: BLE001 - the control link survives a dropped preview
            logger.debug("Ignoring live preview checkpoint failure from %s", device_id, exc_info=True)

    loop = asyncio.get_running_loop()
    head: _ReplySnapshot | None = None
    pending: RuntimeEventBatchIngest | None = None
    deadline = 0.0
    while True:
        # One pending frame per connection. Never slide the deadline when a
        # newer snapshot arrives, even if queue.get() never needs to suspend.
        if pending is not None and loop.time() >= deadline:
            await checkpoint(pending)
            pending = None
            deadline = loop.time() + _PREVIEW_CHECKPOINT_SECONDS
        try:
            async with asyncio.timeout_at(deadline if pending is not None else None):
                batch = await queue.get()
        except TimeoutError:
            continue
        try:
            payload = RuntimeEventBatchIngest.model_validate({"events": batch})
            current = _reply_snapshot(payload)
            observe_runtime_events(payload.events)
        except Exception:  # noqa: BLE001 - malformed frames must not break control
            logger.debug("Ignoring live preview batch failure from %s", device_id, exc_info=True)
            continue
        if head is not None and current is not None and current.extends(head) and loop.time() < deadline:
            if pending is not None:
                record_coalesced_preview()
            pending = payload
        else:
            if pending is not None:
                await checkpoint(pending)
                pending = None
            await checkpoint(payload)
            deadline = loop.time() + _PREVIEW_CHECKPOINT_SECONDS
        head = current


def _command_result_outcome_is_indeterminate(message: Mapping[str, Any]) -> bool:
    if not str(message.get("command_id") or "").startswith("managed-control:"):
        return False
    if message.get("ok") is False:
        error = message.get("error")
        return isinstance(error, Mapping) and str(error.get("code") or "").strip() == "command_indeterminate"
    if message.get("ok") is True:
        result = message.get("result")
        return not isinstance(result, Mapping) or "exit_code" not in result
    return False


def _auth_disabled_identity(hello: Mapping[str, Any]) -> tuple[int, str]:
    # Keep the tokenless WebSocket owner aligned with the HTTP/session machine
    # surfaces.  The canonical resolver owns the single-tenant active-owner
    # lookup and its empty-catalog bootstrap semantics.
    owner_id = _resolve_agents_owner_id(None, None)
    device_id = str(hello.get("device_id") or hello.get("machine_name") or "test-machine").strip()
    return owner_id, device_id or "test-machine"


def _validate_websocket_device_token(websocket: WebSocket) -> DeviceToken | None:
    token = websocket.headers.get("x-agents-token")
    if not token:
        return None
    if not token.startswith("zdt_"):
        return None
    return _validate_device_token_for_request(token)


def _control_identity(
    hello: Mapping[str, Any],
    token: DeviceToken | None,
    *,
    auth_disabled: bool,
) -> tuple[int, str] | None:
    """Resolve the same device identity used by the HTTP agents surface."""

    if token is None:
        return _auth_disabled_identity(hello) if auth_disabled else None

    device_id = str(token.device_id)
    hello_device_id = str(hello.get("device_id") or "").strip()
    if hello_device_id and hello_device_id != device_id:
        return None
    return int(token.owner_id), device_id


async def _reconcile_machine_control_operation_result(
    message: dict[str, Any],
    *,
    owner_id: int,
    device_id: str,
) -> bool:
    if _command_result_outcome_is_indeterminate(message):
        logger.warning(
            "Leaving indeterminate machine control operation open for command_id=%s",
            message.get("command_id"),
        )
        return False
    catalogd = get_catalogd_client()
    if catalogd is None:
        raise CatalogUnavailable("catalogd is not supervised")
    result = await catalogd.call(
        "control.command_result.apply.v2",
        {
            "owner_id": owner_id,
            "device_id": device_id,
            "message": message,
        },
        timeout_seconds=2.0,
    )
    if (
        type(result.get("matched")) is not bool
        or result.get("match_kind") not in {None, "operation", "input_receipt"}
        or not isinstance(result.get("commit_seq"), str)
        or not result["commit_seq"].isdecimal()
    ):
        raise CatalogUnavailable("catalog returned an invalid command result")
    return result["matched"]


async def _close_control_ws(websocket: WebSocket, *, code: int = 1008, reason: str) -> None:
    try:
        await websocket.close(code=code, reason=reason)
    except RuntimeError:
        logger.debug("Ignoring machine control websocket close race: %s", reason)


async def _reconcile_console_turns_while_connected(*, owner_id: int, device_id: str, registry) -> None:
    """Retry durable starting turns for as long as this control link is alive.

    A turn can become stuck in `starting` at any time while connected: its
    reply can be ambiguous, or the request that dispatched it can be cancelled
    before it records the reply. Re-running the same run id is safe: a command
    still in flight is joined, the engine's turn claim registry makes the start
    idempotent, and a terminal claim is replayed rather than spawned.
    """
    while True:
        try:
            outcomes = await reconcile_starting_console_turns_for_device(
                None,
                owner_id=owner_id,
                device_id=device_id,
                registry=registry,
            )
            if outcomes:
                logger.info(
                    "Reconciled %d starting Console turn(s) owner=%s device=%s states=%s",
                    len(outcomes),
                    owner_id,
                    device_id,
                    ",".join(outcome.state for outcome in outcomes),
                )
        except asyncio.CancelledError:
            raise
        except Exception:  # noqa: BLE001
            logger.exception(
                "Failed to reconcile starting Console turns owner=%s device=%s",
                owner_id,
                device_id,
            )
        await asyncio.sleep(CONSOLE_RECONCILE_INTERVAL_SECS)


@router.websocket("/ws")
async def machine_control_websocket(websocket: WebSocket) -> None:
    settings = get_settings()
    worker_id = websocket.query_params.get("worker")
    worker_token = set_test_worker_id(worker_id) if worker_id else None
    registry = get_machine_control_channel_registry()
    owner_id: int | None = None
    device_id: str | None = None
    console_reconcile_task: asyncio.Task[None] | None = None
    preview_consumer_task: asyncio.Task[None] | None = None
    runtime = None
    runtime_admission_held = False

    try:
        # Only a Machine Agent may hold this socket, and Machine Agents are
        # native clients that send no Origin. An Origin means a browser page
        # opened it; with auth disabled it would otherwise take over a machine.
        if websocket.headers.get("origin") is not None:
            await _close_control_ws(websocket, reason="Browser origins may not open the machine control channel")
            return

        if not settings.testing and not settings.single_tenant:
            await _close_control_ws(websocket, code=1011, reason="Multi-tenant agents control is not implemented")
            return

        # Authenticate *before* accepting the handshake, the same way
        # routers/websocket.py does. One event loop serves every connection, so
        # an unauthenticated caller must never reach the point where the server
        # holds an accepted socket and waits on it.
        token = await asyncio.to_thread(_validate_websocket_device_token, websocket)
        if token is None and not settings.auth_disabled:
            await _close_control_ws(websocket, code=4401, reason="Invalid or missing device token")
            return
        runtime = runtime_admission()
        admitted, _details = await runtime.try_admit(path="/api/agents/control/ws")
        if not admitted:
            await _close_control_ws(websocket, code=1012, reason="host.lifecycle")
            return
        runtime_admission_held = True

        # Name the caller for the access log, in the same format the HTTP
        # machine surface stamps (dependencies/agents_auth.py). The owner-bound
        # credential is validated above and was otherwise thrown away for
        # logging purposes. Not from the ``hello`` frame below: that arrives
        # after accept and its ``device_id`` is attacker-chosen.
        websocket.state.principal = f"device:{token.id}" if token is not None else "auth-disabled"

        await websocket.accept()

        try:
            hello = await asyncio.wait_for(websocket.receive_json(), timeout=CONTROL_HELLO_TIMEOUT_SECS)
        except TimeoutError:
            await _close_control_ws(websocket, reason="Timed out waiting for hello message")
            return
        except WebSocketDisconnect:
            return
        except Exception:
            await _close_control_ws(websocket, reason="Invalid hello message")
            return

        if not isinstance(hello, Mapping) or hello.get("type") != "hello":
            await _close_control_ws(websocket, reason="Expected hello message")
            return

        identity = _control_identity(hello, token, auth_disabled=settings.auth_disabled)
        if identity is None:
            await _close_control_ws(websocket, reason="Device token does not match hello device_id")
            return
        owner_id, device_id = identity

        try:
            supports_raw = hello.get("supports") or []
            supports = [str(item) for item in supports_raw] if isinstance(supports_raw, list) else []
            registered = await registry.register(
                owner_id=owner_id,
                device_id=device_id,
                machine_name=str(hello.get("machine_name") or device_id),
                engine_build=str(hello.get("engine_build") or "") or None,
                supports=supports,
                provider_readiness=hello.get("provider_readiness"),
                provider_models=hello.get("provider_models"),
                websocket=websocket,
                yield_if_connected=hello.get("yield") is True,
            )
            if not registered:
                owner_id = device_id = None
                await _close_control_ws(
                    websocket,
                    code=CLOSE_DEVICE_TAKEN,
                    reason="another Machine Agent is connected as this machine",
                )
                return
            await websocket.send_json(runtime.host_lifecycle())
            await websocket.send_json({"type": "hello_ack", "runtime_epoch": runtime.runtime_epoch, "admission": runtime.admission})
        finally:
            await runtime.release()
            runtime_admission_held = False
        console_reconcile_task = asyncio.create_task(
            _reconcile_console_turns_while_connected(
                owner_id=owner_id,
                device_id=device_id,
                registry=registry,
            )
        )
        preview_queue: asyncio.Queue[list[dict[str, Any]]] = asyncio.Queue(maxsize=CONTROL_LIVE_PREVIEW_QUEUE_MAX)
        preview_consumer_task = asyncio.create_task(_consume_control_live_previews(queue=preview_queue, token=token, device_id=device_id))

        while True:
            try:
                packet = await asyncio.wait_for(
                    websocket.receive(),
                    timeout=CONTROL_HEARTBEAT_TIMEOUT_SECS,
                )
            except TimeoutError:
                logger.info(
                    "Machine control websocket timed out waiting for heartbeat owner=%s device=%s",
                    owner_id,
                    device_id,
                )
                break
            except (WebSocketDisconnect, RuntimeError):
                # RuntimeError: the registry closed this socket when a newer
                # connection for the machine replaced it.
                break

            if packet["type"] == "websocket.disconnect":
                break
            if packet.get("bytes") is not None:
                block = decode_block(packet["bytes"])
                if block is not None:
                    await registry.complete_command(block, owner_id=owner_id, device_id=device_id)
                continue
            message = json.loads(packet["text"])
            message_type = message.get("type")
            if message_type == "heartbeat":
                await registry.mark_seen(owner_id=owner_id, device_id=device_id, websocket=websocket)
                try:
                    await websocket.send_json({"type": "heartbeat_ack"})
                except (WebSocketDisconnect, RuntimeError):
                    break
            elif message_type == "command_result":
                await registry.mark_seen(owner_id=owner_id, device_id=device_id, websocket=websocket)
                matched = await registry.complete_command(message, owner_id=owner_id, device_id=device_id)
                if not matched:
                    try:
                        matched = await _reconcile_machine_control_operation_result(
                            message,
                            owner_id=owner_id,
                            device_id=device_id,
                        )
                    except (CatalogUnavailable, CatalogRemoteError):
                        logger.exception(
                            "Catalog unavailable reconciling machine operation command_id=%s",
                            message.get("command_id"),
                        )
                    except Exception:  # noqa: BLE001
                        logger.exception(
                            "Failed to reconcile machine operation result command_id=%s",
                            message.get("command_id"),
                        )
            elif message_type == "readiness_update":
                supports_raw = message.get("supports")
                await registry.update_capabilities(
                    owner_id=owner_id,
                    device_id=device_id,
                    websocket=websocket,
                    supports=[str(item) for item in supports_raw] if isinstance(supports_raw, list) else None,
                    provider_readiness=message.get("provider_readiness"),
                    provider_models=message.get("provider_models"),
                )
            elif message_type == "runtime_events":
                await registry.mark_seen(owner_id=owner_id, device_id=device_id, websocket=websocket)
                raw_events = message.get("events")
                if (
                    isinstance(raw_events, list)
                    and 0 < len(raw_events) <= CONTROL_LIVE_PREVIEW_MAX_EVENTS_PER_FRAME
                    and all(isinstance(ev, dict) and ev.get("kind") == "progress_signal" for ev in raw_events)
                ):
                    try:
                        preview_queue.put_nowait(raw_events)
                    except asyncio.QueueFull:
                        pass
            else:
                logger.warning("Unknown machine control message type from %s: %s", device_id, message_type)
    finally:
        if runtime_admission_held and runtime is not None:
            await runtime.release()
        if preview_consumer_task is not None and not preview_consumer_task.done():
            preview_consumer_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await preview_consumer_task
        if console_reconcile_task is not None and not console_reconcile_task.done():
            console_reconcile_task.cancel()
            with contextlib.suppress(asyncio.CancelledError):
                await console_reconcile_task
        if owner_id is not None and device_id is not None:
            await registry.unregister(owner_id=owner_id, device_id=device_id, websocket=websocket)
        if worker_token is not None:
            reset_test_worker_id(worker_token)
