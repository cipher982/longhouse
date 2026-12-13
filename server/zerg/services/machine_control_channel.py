"""Machine Agent managed-control WebSocket registry."""

from __future__ import annotations

import asyncio
import logging
import time
import uuid
from dataclasses import dataclass
from dataclasses import replace
from datetime import datetime
from datetime import timezone
from types import MappingProxyType
from typing import Any
from typing import Mapping

from fastapi import WebSocket

from zerg.services.session_pubsub import publish_machines_update

logger = logging.getLogger(__name__)

# How long a user action waits for a Machine Agent that is not connected right
# now. A Runtime Host restart drops every control channel, and the engine is
# back within a second or so (2026-12-06: a Console send landed in the 0.4 s
# between cube-ws reconnecting twice and failed "does not advertise
# codex.turn_start"). Short enough that an offline machine still fails fast.
CAPABILITY_RECONNECT_GRACE_SECONDS = 5.0
# How long a machine this process disconnected for its own handoff still reads
# as connected here. A shutting-down process exits in seconds.
HANDOFF_PRESENCE_SECONDS = 60.0


@dataclass(frozen=True)
class MachineControlConnectionInfo:
    owner_id: int
    device_id: str
    machine_name: str | None
    engine_build: str | None
    supports: frozenset[str]
    # Per-provider readiness from the hello frame: whether each provider can
    # actually run here now, and why not when it cannot. supports[] says what
    # the engine can drive; this says what the machine can do.
    provider_readiness: Mapping[str, Mapping[str, Any]]
    connected_at: datetime
    last_seen_at: datetime
    # Per-provider models the CLI on this machine reports from its own files:
    # ``{"default": {"model", "label"} | None, "models": [{"model", "label"}]}``.
    # See ``engine/src/provider_models.rs``; the launch picker merges it with history.
    provider_models: Mapping[str, Mapping[str, Any]] = MappingProxyType({})


def _normalized_readiness(payload: Mapping[str, Any] | None) -> Mapping[str, Mapping[str, Any]]:
    """Keep only well-formed readiness entries from an engine we do not control.

    An older engine sends nothing, which must read as "no readiness reported"
    rather than as every provider being unready -- absence of evidence is not a
    verdict, and inventing one here would block launches that work.
    """

    if not isinstance(payload, Mapping):
        return {}
    normalized: dict[str, Mapping[str, Any]] = {}
    for provider, entry in payload.items():
        if not isinstance(entry, Mapping):
            continue
        state = entry.get("state")
        if not isinstance(state, str) or not state.strip():
            continue
        normalized[str(provider)] = {
            "state": state,
            **{
                key: str(entry[key])
                for key in ("detail", "credential_override", "remediation", "probe_state", "auth_failure_reason")
                if isinstance(entry.get(key), str)
            },
        }
    return normalized


# One provider's rows are a menu, not a dump. The engine sends at most 40
# (provider_models.rs MAX_MODELS); this bounds an engine we do not control.
MAX_REPORTED_MODELS = 50


def _clean_text(value: Any, limit: int) -> str | None:
    if not isinstance(value, str):
        return None
    text = value.strip()
    return text[:limit] if text else None


def _clean_effort_list(raw: Any) -> list[str]:
    if not isinstance(raw, list):
        return []
    out: list[str] = []
    seen: set[str] = set()
    for item in raw:
        level = _clean_text(item, 32)
        if level is None:
            continue
        low = level.lower()
        if low in seen:
            continue
        seen.add(low)
        out.append(low)
        if len(out) >= 12:
            break
    return out


def _normalized_provider_models(payload: Mapping[str, Any] | None) -> Mapping[str, Mapping[str, Any]]:
    """Keep only well-formed model reports; an older engine sends none."""

    if not isinstance(payload, Mapping):
        return {}
    normalized: dict[str, Mapping[str, Any]] = {}
    for provider, entry in payload.items():
        if not isinstance(entry, Mapping):
            continue
        provider_key = str(provider).strip().lower()
        if not provider_key:
            continue
        models: list[dict[str, Any]] = []
        seen: set[str] = set()
        raw_models = entry.get("models")
        for row in raw_models if isinstance(raw_models, list) else []:
            model = _clean_text(row.get("model"), 255) if isinstance(row, Mapping) else None
            if model is None or model.casefold() in seen:
                continue
            seen.add(model.casefold())
            item: dict[str, Any] = {
                "model": model,
                "label": _clean_text(row.get("label"), 120),
            }
            upstream = _clean_text(row.get("upstream_provider"), 64)
            if upstream:
                item["upstream_provider"] = upstream
            efforts = _clean_effort_list(row.get("efforts"))
            if efforts:
                item["efforts"] = efforts
            default_effort = _clean_text(row.get("default_effort"), 32)
            if default_effort:
                item["default_effort"] = default_effort.lower()
            models.append(item)
            if len(models) >= MAX_REPORTED_MODELS:
                break
        default = None
        raw_default = entry.get("default")
        if isinstance(raw_default, Mapping):
            model = _clean_text(raw_default.get("model"), 255)
            label = _clean_text(raw_default.get("label"), 120)
            upstream = _clean_text(raw_default.get("upstream_provider"), 64)
            effort = _clean_text(raw_default.get("effort"), 32)
            if model or label or effort or upstream:
                default = {
                    "model": model,
                    "label": label,
                    "upstream_provider": upstream,
                    "effort": effort.lower() if effort else None,
                }
        if models or default:
            normalized[provider_key] = {"default": default, "models": models}
    return normalized


@dataclass(frozen=True)
class MachineControlCommandResponse:
    transport_ok: bool
    message: Mapping[str, Any] | None = None
    error: str | None = None
    # When transport failed, whether the command could have been received.
    #
    # "not_sent" means it provably never left us: no channel, or the send
    # itself raised. Retrying is free. "ambiguous" means we stopped waiting, so
    # the engine may already have accepted and run it and a retry could
    # duplicate. Callers must not infer this from error text.
    delivery_certainty: str | None = None


@dataclass
class _MachineControlConnection:
    info: MachineControlConnectionInfo
    websocket: WebSocket
    send_lock: asyncio.Lock


@dataclass
class _PendingCommand:
    command_type: str
    key: tuple[int, str]
    future: asyncio.Future[Mapping[str, Any]]


def _utc_now() -> datetime:
    return datetime.now(timezone.utc)


# Close code for a control channel whose device another connection holds: a
# newer connection replaced it, or it asked to yield and the device was taken.
# The engine reads it as "another Machine Agent is this machine" and backs off
# instead of taking the channel back.
CLOSE_DEVICE_TAKEN = 4409


async def _close_replaced(connection: _MachineControlConnection, reason: str) -> None:
    """Close a replaced channel so its agent stops waiting for commands on it."""
    try:
        async with asyncio.timeout(2):
            async with connection.send_lock:
                await connection.websocket.close(code=CLOSE_DEVICE_TAKEN, reason=reason)
    except Exception:  # noqa: BLE001 - the old socket is often already dead
        logger.debug("Replaced machine control channel was already closed", exc_info=True)


class MachineControlChannelRegistry:
    """In-memory registry for typed Machine Agent control channels."""

    def __init__(self) -> None:
        self._connections: dict[tuple[int, str], _MachineControlConnection] = {}
        self._pending: dict[str, _PendingCommand] = {}
        self._lock = asyncio.Lock()
        self._changed = asyncio.Event()
        # When each device's channel last dropped (monotonic). A command for a
        # device that dropped moments ago waits out its reconnect; one offline
        # for longer than the grace fails at once.
        self._disconnected_at: dict[tuple[int, str], float] = {}
        # Machines this process itself disconnected to hand the host to its
        # successor (drain complete). They did not go offline: until this
        # process exits, its reads keep describing them as they were, so a page
        # still reading here during the handoff does not show "The machine
        # running this session is offline" and disable Send for the few
        # seconds before the successor takes the channel back. Bounded by
        # HANDOFF_PRESENCE_SECONDS, so a process that stays up (a rolled-back
        # handoff) does not vouch for a machine that never came back.
        self._handed_off: dict[tuple[int, str], tuple[MachineControlConnectionInfo, float]] = {}

    def _handed_off_info(self, key: tuple[int, str]) -> MachineControlConnectionInfo | None:
        entry = self._handed_off.get(key)
        if entry is None:
            return None
        info, handed_at = entry
        if time.monotonic() - handed_at > HANDOFF_PRESENCE_SECONDS:
            self._handed_off.pop(key, None)
            return None
        return info

    def _notify_changed(self) -> None:
        changed, self._changed = self._changed, asyncio.Event()
        changed.set()

    async def wait_supports(
        self,
        *,
        owner_id: int,
        device_id: str,
        capability: str,
        timeout: float = CAPABILITY_RECONNECT_GRACE_SECONDS,
    ) -> bool:
        """``supports``, but riding out a Machine Agent reconnect of up to ``timeout`` seconds."""
        loop = asyncio.get_running_loop()
        deadline = loop.time() + timeout
        while True:
            if self.supports(owner_id=owner_id, device_id=device_id, capability=capability):
                return True
            remaining = deadline - loop.time()
            if remaining <= 0:
                return False
            changed = self._changed
            try:
                await asyncio.wait_for(changed.wait(), remaining)
            except TimeoutError:
                return self.supports(owner_id=owner_id, device_id=device_id, capability=capability)

    async def register(
        self,
        *,
        owner_id: int,
        device_id: str,
        machine_name: str | None,
        engine_build: str | None,
        supports: list[str] | tuple[str, ...] | set[str] | frozenset[str],
        provider_readiness: Mapping[str, Any] | None = None,
        provider_models: Mapping[str, Any] | None = None,
        websocket: WebSocket,
        yield_if_connected: bool = False,
    ) -> bool:
        """Make ``websocket`` this device's control channel; the newest connection wins.

        A channel already registered for the device is replaced, failed and
        closed with ``CLOSE_DEVICE_TAKEN``, so a stale or duplicate Machine
        Agent stops receiving commands. ``yield_if_connected`` (an agent that
        was replaced and is checking whether the device is free) registers only
        when no channel holds the device; returns whether it registered.
        """
        key = (owner_id, device_id)
        now = _utc_now()
        info = MachineControlConnectionInfo(
            owner_id=owner_id,
            device_id=device_id,
            machine_name=machine_name,
            engine_build=engine_build,
            supports=frozenset(str(item) for item in supports if str(item).strip()),
            provider_readiness=_normalized_readiness(provider_readiness),
            connected_at=now,
            last_seen_at=now,
            provider_models=_normalized_provider_models(provider_models),
        )
        async with self._lock:
            # A real channel again: from here a drop is a real disconnect.
            self._handed_off.pop(key, None)
            replaced = self._connections.get(key)
            if replaced is not None and replaced.websocket is websocket:
                replaced = None
            if replaced is not None and yield_if_connected:
                logger.info(
                    "Machine control channel for owner=%s device=%s stays with the agent connected since %s; "
                    "a yielding agent (build %s) was turned away",
                    owner_id,
                    device_id,
                    replaced.info.connected_at.isoformat(),
                    engine_build,
                )
                return False
            if replaced is not None:
                self._fail_pending_for_key(key, "Machine control channel was replaced")
            self._connections[key] = _MachineControlConnection(
                info=info,
                websocket=websocket,
                send_lock=asyncio.Lock(),
            )
        if replaced is not None:
            logger.warning(
                "Machine control channel for owner=%s device=%s replaced by a newer connection (build %s); "
                "closing the one connected since %s (build %s) so it stops receiving commands",
                owner_id,
                device_id,
                engine_build,
                replaced.info.connected_at.isoformat(),
                replaced.info.engine_build,
            )
            await _close_replaced(replaced, "replaced by a newer connection for this machine")
        self._notify_changed()
        logger.info("Registered machine control channel for owner=%s device=%s", owner_id, device_id)
        publish_machines_update(owner_id=owner_id, device_id=device_id, reason="connected")
        return True

    async def update_capabilities(
        self,
        *,
        owner_id: int,
        device_id: str,
        websocket: WebSocket,
        supports: list[str] | tuple[str, ...] | set[str] | frozenset[str] | None,
        provider_readiness: Mapping[str, Any] | None,
        provider_models: Mapping[str, Any] | None = None,
    ) -> bool:
        """Replace supports/readiness/models from a live ``readiness_update`` frame.

        The hello frame is only a snapshot: a user who signs in to a provider
        or installs its CLI after the engine connected would otherwise stay
        "not ready" until the next reconnect. Only the connection that sent
        the frame may update its own entry.
        """
        key = (owner_id, device_id)
        async with self._lock:
            connection = self._connections.get(key)
            if connection is None or connection.websocket is not websocket:
                return False
            info = connection.info
            next_supports = frozenset(str(item) for item in supports if str(item).strip()) if supports is not None else info.supports
            next_readiness = _normalized_readiness(provider_readiness) if provider_readiness is not None else info.provider_readiness
            next_models = _normalized_provider_models(provider_models) if provider_models is not None else info.provider_models
            changed = next_supports != info.supports or next_readiness != info.provider_readiness
            connection.info = replace(
                info,
                supports=next_supports,
                provider_readiness=next_readiness,
                provider_models=next_models,
                last_seen_at=_utc_now(),
            )
        # An engine repeats its readiness when nothing moved; only a real
        # change is worth rebuilding every open directory for. Models are read
        # on demand by the launch picker and never need a directory rebuild.
        if changed:
            self._notify_changed()
            publish_machines_update(owner_id=owner_id, device_id=device_id, reason="capabilities")
        return True

    def provider_readiness_state(self, *, owner_id: int, device_id: str, provider: str) -> Mapping[str, Any] | None:
        info = self.info(owner_id=owner_id, device_id=device_id)
        if info is None:
            return None
        return info.provider_readiness.get(provider)

    def provider_models(self, *, owner_id: int, device_id: str, provider: str) -> Mapping[str, Any] | None:
        info = self.info(owner_id=owner_id, device_id=device_id)
        if info is None:
            return None
        return info.provider_models.get(provider)

    async def unregister(self, *, owner_id: int, device_id: str, websocket: WebSocket) -> bool:
        key = (owner_id, device_id)
        async with self._lock:
            connection = self._connections.get(key)
            if connection is None or connection.websocket is not websocket:
                return False
            del self._connections[key]
            self._disconnected_at[key] = time.monotonic()
            self._fail_pending_for_key(key, "Machine control channel disconnected")
            handed_off = self._handed_off_info(key) is not None
        self._notify_changed()
        if handed_off:
            logger.info("Machine control channel handed off owner=%s device=%s", owner_id, device_id)
            return True
        logger.info("Unregistered machine control channel for owner=%s device=%s", owner_id, device_id)
        publish_machines_update(owner_id=owner_id, device_id=device_id, reason="disconnected")
        return True

    async def mark_seen(self, *, owner_id: int, device_id: str, websocket: WebSocket | None = None) -> None:
        # Deliberately no machines wake: a heartbeat moves last_seen_at only.
        # A replaced channel's last frames must not vouch for its successor.
        key = (owner_id, device_id)
        async with self._lock:
            connection = self._connections.get(key)
            if connection is None or (websocket is not None and connection.websocket is not websocket):
                return
            connection.info = replace(connection.info, last_seen_at=_utc_now())

    def info(self, *, owner_id: int, device_id: str) -> MachineControlConnectionInfo | None:
        key = (owner_id, device_id)
        connection = self._connections.get(key)
        if connection is not None:
            return connection.info
        return self._handed_off_info(key)

    def list_for_owner(self, *, owner_id: int) -> list[MachineControlConnectionInfo]:
        """Return infos for every connected machine belonging to owner, and any handed to a successor."""
        infos = {device: connection.info for (conn_owner, device), connection in self._connections.items() if conn_owner == owner_id}
        for handed_owner, device in list(self._handed_off):
            info = self._handed_off_info((handed_owner, device)) if handed_owner == owner_id else None
            if info is not None:
                infos.setdefault(device, info)
        return list(infos.values())

    async def broadcast_host_lifecycle(self, frame: Mapping[str, Any], *, close_after: bool = False) -> int:
        """Send a host.lifecycle text frame to every connected Machine Agent."""
        async with self._lock:
            connections = tuple(self._connections.values())
            if close_after:
                handed_at = time.monotonic()
                for key, connection in self._connections.items():
                    self._handed_off[key] = (connection.info, handed_at)

        async def send(connection: _MachineControlConnection) -> bool:
            acquired = False
            try:
                await asyncio.wait_for(connection.send_lock.acquire(), timeout=1.0)
                acquired = True
                await asyncio.wait_for(connection.websocket.send_json(dict(frame)), timeout=1.0)
                if close_after:
                    await asyncio.wait_for(
                        connection.websocket.close(code=1012, reason="host.lifecycle"),
                        timeout=1.0,
                    )
                return True
            except Exception as exc:
                logger.debug("Could not publish host.lifecycle to machine control channel: %s", exc)
                if close_after:
                    try:
                        await asyncio.wait_for(
                            connection.websocket.close(code=1012, reason="host.lifecycle"),
                            timeout=1.0,
                        )
                    except Exception as close_exc:
                        logger.debug("Could not close machine control channel for host lifecycle: %s", close_exc)
                return False
            finally:
                if acquired:
                    connection.send_lock.release()

        results = await asyncio.gather(*(send(connection) for connection in connections))
        return sum(results)

    def is_online(self, *, owner_id: int, device_id: str) -> bool:
        key = (owner_id, device_id)
        return key in self._connections or self._handed_off_info(key) is not None

    def supports(self, *, owner_id: int, device_id: str, capability: str) -> bool:
        info = self.info(owner_id=owner_id, device_id=device_id)
        return info is not None and capability in info.supports

    async def send_command(
        self,
        *,
        owner_id: int,
        device_id: str,
        session_id: str | None,
        command_type: str,
        payload: Mapping[str, Any] | None = None,
        timeout_secs: int = 15,
        command_id: str | None = None,
    ) -> MachineControlCommandResponse:
        key = (owner_id, device_id)
        command_id = command_id or str(uuid.uuid4())
        failed_websocket: WebSocket | None = None
        while True:
            response = await self._send_command_once(
                key=key,
                session_id=session_id,
                command_type=command_type,
                payload=payload,
                timeout_secs=timeout_secs,
                command_id=command_id,
                failed_websocket=failed_websocket,
            )
            if isinstance(response, MachineControlCommandResponse):
                return response
            # Not sent: the channel was mid-reconnect. Nothing reached the
            # engine, so trying the next connection cannot deliver it twice.
            failed_websocket = response

    async def _wait_for_reconnect(self, key: tuple[int, str], changed: asyncio.Event) -> bool:
        """Wait for a channel change if ``key`` dropped within the grace; False when it is simply offline."""
        dropped_at = self._disconnected_at.get(key)
        if dropped_at is None:
            return False
        remaining = CAPABILITY_RECONNECT_GRACE_SECONDS - (time.monotonic() - dropped_at)
        if remaining <= 0:
            return False
        try:
            await asyncio.wait_for(changed.wait(), remaining)
        except TimeoutError:
            pass
        return True

    async def _send_command_once(
        self,
        *,
        key: tuple[int, str],
        session_id: str | None,
        command_type: str,
        payload: Mapping[str, Any] | None,
        timeout_secs: int,
        command_id: str,
        failed_websocket: WebSocket | None,
    ) -> MachineControlCommandResponse | WebSocket:
        """One delivery attempt; returns the websocket a frame could not be written to, to retry on the next one."""
        loop = asyncio.get_running_loop()
        future: asyncio.Future[Mapping[str, Any]] = loop.create_future()
        should_send = True
        while True:
            async with self._lock:
                connection = self._connections.get(key)
                changed = self._changed
                if connection is not None and connection.websocket is not failed_websocket:
                    pending = self._pending.get(command_id)
                    if pending is not None:
                        if pending.key != key:
                            return MachineControlCommandResponse(
                                transport_ok=False,
                                delivery_certainty="not_sent",
                                error="Machine Agent control command id is already in flight for another connection",
                            )
                        future = pending.future
                        should_send = False
                    else:
                        self._pending[command_id] = _PendingCommand(key=key, future=future, command_type=command_type)
                    websocket = connection.websocket
                    send_lock = connection.send_lock
                    break
            # A Machine Agent reconnects within about a second of a drop (a
            # Runtime Host restart, or its own reconnect after hello). A command
            # that lands in that gap waits for it instead of failing the user's
            # send with "offline" (engine-compat, 2026-12-07).
            if not await self._wait_for_reconnect(key, changed):
                return MachineControlCommandResponse(
                    transport_ok=False,
                    delivery_certainty="not_sent",
                    error="Machine Agent control channel is offline",
                )

        frame = {
            "type": "command",
            "command_id": command_id,
            "command_type": command_type,
            "payload": dict(payload or {}),
        }
        if session_id is not None:
            frame["session_id"] = session_id
        if should_send:
            try:
                async with send_lock:
                    await websocket.send_json(frame)
            except Exception as exc:
                async with self._lock:
                    pending = self._pending.pop(command_id, None)
                if pending is not None and not pending.future.done():
                    pending.future.set_exception(RuntimeError("Failed to send command to Machine Agent control channel"))
                    pending.future.exception()
                logger.warning(
                    "Failed to send machine control command %s to owner=%s device=%s: %s",
                    command_id,
                    key[0],
                    key[1],
                    exc,
                )
                if failed_websocket is None:
                    # The socket broke under this frame, so the engine is about
                    # to reconnect: try the next connection once, within the grace.
                    self._disconnected_at[key] = time.monotonic()
                    return websocket
                return MachineControlCommandResponse(
                    transport_ok=False,
                    delivery_certainty="not_sent",
                    error="Failed to send command to Machine Agent control channel",
                )

        try:
            message = await asyncio.wait_for(asyncio.shield(future), timeout=max(1, int(timeout_secs)))
        except asyncio.CancelledError:
            if command_type == "session.file_block":
                async with self._lock:
                    self._pending.pop(command_id, None)
                future.cancel()
            raise
        except TimeoutError:
            async with self._lock:
                pending = self._pending.pop(command_id, None)
            if pending is not None and not pending.future.done():
                pending.future.set_exception(RuntimeError(f"Machine Agent control command timed out after {timeout_secs} seconds"))
                pending.future.exception()
            return MachineControlCommandResponse(
                transport_ok=False,
                delivery_certainty="ambiguous",
                error=f"Machine Agent control command timed out after {timeout_secs} seconds",
            )
        except Exception as exc:
            async with self._lock:
                self._pending.pop(command_id, None)
            return MachineControlCommandResponse(
                transport_ok=False,
                delivery_certainty="ambiguous",
                error=str(exc),
            )

        return MachineControlCommandResponse(transport_ok=True, message=message)

    async def complete_command(
        self,
        message: Mapping[str, Any],
        *,
        owner_id: int | None = None,
        device_id: str | None = None,
    ) -> bool:
        command_id = str(message.get("command_id") or "").strip()
        if not command_id:
            return False
        async with self._lock:
            pending = self._pending.get(command_id)
            if pending is not None and owner_id is not None and device_id is not None:
                if pending.key != (owner_id, device_id):
                    logger.warning(
                        "Received command_result for command_id=%s from wrong owner/device",
                        command_id,
                    )
                    return False
            if pending is not None and "block" in message and pending.command_type != "session.file_block":
                return False
            if pending is not None:
                self._pending.pop(command_id, None)
        if pending is None:
            logger.warning("Received command_result for unknown command_id=%s", command_id)
            return False
        if not pending.future.done():
            pending.future.set_result(message)
        return True

    async def clear_for_tests(self) -> None:
        async with self._lock:
            for pending in self._pending.values():
                if not pending.future.done():
                    pending.future.set_exception(RuntimeError("Machine control registry reset"))
            self._pending.clear()
            self._connections.clear()
            self._disconnected_at.clear()
            self._handed_off.clear()

    def _fail_pending_for_key(self, key: tuple[int, str], message: str) -> None:
        for command_id, pending in list(self._pending.items()):
            if pending.key != key:
                continue
            self._pending.pop(command_id, None)
            if not pending.future.done():
                pending.future.set_exception(RuntimeError(message))


_registry: MachineControlChannelRegistry | None = None


def get_machine_control_channel_registry() -> MachineControlChannelRegistry:
    global _registry
    if _registry is None:
        _registry = MachineControlChannelRegistry()
    return _registry


async def capability_ready(registry: Any, *, owner_id: int, device_id: str, capability: str) -> bool:
    """Whether ``device_id`` serves ``capability``, waiting out a brief reconnect when the registry can."""
    wait = getattr(registry, "wait_supports", None)
    if wait is None:
        return bool(registry.supports(owner_id=owner_id, device_id=device_id, capability=capability))
    return bool(await wait(owner_id=owner_id, device_id=device_id, capability=capability))
