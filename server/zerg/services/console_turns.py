"""Provider-neutral durable Console turn creation."""

from __future__ import annotations

import asyncio
import hashlib
import logging
import time
from collections.abc import Coroutine
from dataclasses import dataclass
from datetime import datetime
from datetime import timezone
from typing import TYPE_CHECKING
from typing import Any
from uuid import UUID
from uuid import uuid4

from sqlalchemy.orm import Session

from zerg.catalogd.client import MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS
from zerg.services.bug_reports import read_manifest
from zerg.services.console_turn_failures import console_terminal_failure
from zerg.services.session_turns import SESSION_TURN_STATE_ACTIVE
from zerg.services.session_turns import SESSION_TURN_STATE_CANCELLED
from zerg.services.session_turns import SESSION_TURN_STATE_COMPLETED
from zerg.services.session_turns import SESSION_TURN_STATE_FAILED
from zerg.services.session_turns import SESSION_TURN_STATE_QUEUED
from zerg.services.session_turns import SESSION_TURN_STATE_STARTING

if TYPE_CHECKING:
    from zerg.services.machine_control_channel import MachineControlCommandResponse

CONSOLE_TURN_START_COMMAND = "session.turn.start"
CONSOLE_TURN_INTERRUPT_COMMAND = "session.turn.interrupt"
CONSOLE_INVOCATION_CLOSE_COMMAND = "session.invocation.close"
CONSOLE_TURN_STEER_COMMAND = "session.turn.steer"
CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS = 10
_BACKGROUND_DISPATCH_TASKS: set[asyncio.Task[Any]] = set()
# `session.turn.start` replies only after the provider process is up. OMP's
# engine adapter waits for the process's `ready` frame (RPC_READY_DEADLINE, 20 s
# in engine/src/console_rpc.rs), then for its identity (8 s, omp_print.rs), then
# writes the prompt (COMMAND_WRITE_STALL, 10 s): 38 s before it gives up and
# answers with an error. Measured `ready` times are 0.24 s on an idle Mac with
# OMP 18.18.9, and 2.6-3.4 s with one 6.4 s on earlier builds, so the engine's
# bounds are far above a healthy start and a flat 10 s is not: terminal-truth
# run 43126815849 pass 16 got a 502 from it on a loaded runner. The host has to
# out-wait the engine's own bound, or a slow but healthy start is reported as
# `turn_start_outcome_unknown`. 45 s is that bound plus 7 s. Other providers
# keep the flat wait.
CONSOLE_TURN_START_REPLY_TIMEOUT_SECONDS_BY_PROVIDER = {"omp": 45}
# A steer sent in a turn's first seconds can reach the Machine Agent before
# the provider has taken the turn (OpenCode booting `opencode serve` and
# recording its prompt on a loaded machine took over 8 s in terminal-truth
# steer_early). The engine waits for the turn for up to 25 s
# (STEER_START_GRACE in engine/src/console_adapter.rs), then may spend a few
# seconds delivering (Codex waits up to 15 s for app-server's answer to
# turn/steer); the host out-waits both, or a delivered steer would be reported
# as `delivery_unknown`.
CONSOLE_STEER_REPLY_TIMEOUT_SECONDS = 45
# Cross-device native fork stages up to 128 MiB of parent transcript (60 s
# engine deadline) before launching the provider CLI, so the host reply wait
# must exceed staging + startup rather than timing out at 10 s and causing
# the reconciler to re-download the archive repeatedly.
CONSOLE_FORK_STAGE_REPLY_TIMEOUT_SECONDS = 75


def console_turn_start_reply_timeout_seconds(provider: str, *, has_fork_stage: bool = False) -> int:
    base = CONSOLE_TURN_START_REPLY_TIMEOUT_SECONDS_BY_PROVIDER.get(provider, CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS)
    return max(base, CONSOLE_FORK_STAGE_REPLY_TIMEOUT_SECONDS) if has_fork_stage else base


# A wake turn's receipt text always names its trigger; this only covers a row
# written without one.
WAKE_FALLBACK_MESSAGE = "Background work update"
# A starting turn is durable across a lost control reply, but it cannot remain
# in FIFO limbo forever when the provider never reaches a settled launch state.
CONSOLE_STARTING_TTL_SECONDS = 5 * 60
logger = logging.getLogger("longhouse.console_latency")


class ConsoleTurnUnavailable(RuntimeError):
    def __init__(self, code: str, message: str) -> None:
        super().__init__(message)
        self.code = code


class ConsoleTurnConflict(RuntimeError):
    pass


@dataclass(frozen=True)
class ConsoleTurnDispatch:
    turn_id: int | None
    run_id: UUID | None
    state: str
    error_code: str | None = None
    error: str | None = None


@dataclass(frozen=True)
class CatalogConsoleTurn:
    turn_id: UUID
    run_id: UUID | None
    state: str
    created: bool
    receipt_id: UUID | None = None
    error_code: str | None = None
    error: str | None = None
    #: catalogd's freshness verdict for the stored row. A newly written turn
    #: is fresh; an idempotent replay may return an old nonterminal one.
    is_fresh: bool = True
    origin: str = "user"


@dataclass(frozen=True)
class ConsoleTurnInterrupt:
    turn_id: UUID | int
    run_id: UUID
    dispatched: bool
    error: str | None = None
    # A parked close only: what it proved about the invocation's processes
    # (`complete | survivors | unverified`; None when the engine did not report
    # it), and the engine's note on anything that went wrong while closing,
    # cleanup and bookkeeping alike.
    cleanup: str | None = None
    close_note: str | None = None


INVOCATION_CLEANUP_OUTCOMES = frozenset({"complete", "survivors", "unverified"})


async def _record_invocation_close_from_reply(
    catalog,
    *,
    session_id: UUID,
    parked: dict[str, object],
    provider: str,
    device_id: str,
    result: dict[str, object],
    cleanup: str | None,
) -> None:
    """Write the close notice from the engine's reply.

    The engine also publishes `invocation_closed` through its outbox, but a
    close whose publication failed is only retained for replay. The reply is
    the same fact, so the notice (and its cleanup line) does not wait on that
    replay; both paths share the `close:<invocation_id>` key, so whichever
    arrives second is a no-op.
    """

    from zerg.services.session_runtime import RuntimeEventIngest

    invocation_id = str(result.get("invocation_id") or "").strip()
    stopped = result.get("stopped")
    if not invocation_id or not isinstance(stopped, list) or not stopped:
        return
    payload: dict[str, object] = {"invocation_id": invocation_id, "reason": "user_stop", "stopped": stopped}
    if cleanup is not None:
        payload["cleanup"] = cleanup
    event = RuntimeEventIngest(
        runtime_key=f"{provider}:{session_id}",
        session_id=session_id,
        thread_id=UUID(str(parked["thread_id"])),
        run_id=UUID(str(parked["run_id"])),
        provider=provider,
        device_id=device_id or None,
        source="console_invocation_close",
        kind="invocation_closed",
        occurred_at=datetime.now(timezone.utc),
        dedupe_key=f"close:{invocation_id}",
        payload=payload,
    )
    try:
        await catalog.call(
            "session.runtime.apply.v2",
            {"events": [event.model_dump(mode="json")]},
            timeout_seconds=1.0,
        )
    except Exception:
        # The engine's retained close event remains the durable retry path.
        logger.warning("Failed to record Console invocation close notice from its reply", exc_info=True)


async def _persist_native_binding_result(catalog, *, turn: dict[str, object], response_message: dict[str, object]) -> None:
    """Persist the exact native file/UUID returned by a Console adapter.

    Pi also emits this binding through its runtime outbox. Recording the adapter
    result here closes the race where a terminal turn claims the next FIFO item
    before that outbox event reaches catalogd.
    """

    provider = str(turn.get("provider") or "").strip().lower()
    if provider not in {"pi", "omp"}:
        return
    result = response_message.get("result")
    if not isinstance(result, dict):
        return
    provider_session_id = str(result.get("provider_thread_id") or result.get("provider_session_id") or "").strip()
    source_path = str(result.get("session_file") or "").strip()
    if not provider_session_id or not source_path:
        return
    binding_identity = ":".join((str(turn["run_id"]), provider_session_id, source_path))
    from zerg.services.session_runtime import RuntimeEventIngest

    occurred_at = datetime.now(timezone.utc)
    event = RuntimeEventIngest(
        runtime_key=f"{provider}:{turn['session_id']}",
        session_id=UUID(str(turn["session_id"])),
        thread_id=UUID(str(turn["thread_id"])),
        run_id=UUID(str(turn["run_id"])),
        provider=provider,
        device_id=str(turn.get("device_id") or "").strip() or None,
        source="console_turn_start",
        kind="binding_signal",
        occurred_at=occurred_at,
        dedupe_key=f"console-binding:{hashlib.sha256(binding_identity.encode('utf-8')).hexdigest()}",
        payload={"provider_session_id": provider_session_id, "source_path": source_path},
    )
    try:
        await catalog.call(
            "session.runtime.apply.v2",
            {"events": [event.model_dump(mode="json")]},
            timeout_seconds=1.0,
        )
    except Exception:
        # The native outbox remains the durable retry path. Do not report a
        # started provider turn as failed solely because this fast writeback
        # raced catalogd availability.
        logger.warning("Failed to persist Pi Console native binding result", exc_info=True)


async def interrupt_console_turn(
    db: Session | None,
    *,
    owner_id: int,
    session_id: UUID,
    registry=None,
) -> ConsoleTurnInterrupt:
    """Interrupt the exact active Console invocation, never a Helm control path."""

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.machine_control_channel import capability_ready
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    turn: dict[str, object] | None
    client = get_catalogd_client()
    if client is None:
        raise ConsoleTurnUnavailable("catalog_unavailable", "Console turn catalog is unavailable")
    result = await client.call(
        "session.console.turn.current.v2",
        {"session_id": str(session_id), "owner_id": owner_id},
    )
    if result.get("found") is not True:
        raise ConsoleTurnUnavailable("session_not_found", "Console session was not found")
    turn = result.get("turn") if isinstance(result.get("turn"), dict) else None
    if turn is None:
        parked = result.get("parked_invocation") if isinstance(result.get("parked_invocation"), dict) else None
        if parked is None or not parked.get("run_id") or not parked.get("thread_id") or not parked.get("turn_id"):
            raise ConsoleTurnUnavailable("no_active_turn", "Session has no active Console turn")
        provider = str(parked.get("provider") or "").strip()
        device_id = str(parked.get("device_id") or "").strip()
        run_id = UUID(str(parked["run_id"]))
        capability = f"{provider}.invocation_close"
        control = registry or get_machine_control_channel_registry()
        if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
            raise ConsoleTurnUnavailable("no_active_turn", "Session has no active Console turn")
        response = await control.send_command(
            owner_id=owner_id,
            device_id=device_id,
            session_id=str(session_id),
            command_type=CONSOLE_INVOCATION_CLOSE_COMMAND,
            payload={
                "provider": provider,
                "run_id": str(run_id),
                "thread_id": str(parked["thread_id"]),
                "reason": "user_stop",
            },
            command_id=f"{run_id}:close",
            timeout_secs=CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS,
        )
        message = dict(response.message or {})
        error = None
        cleanup = None
        close_note = None
        if not response.transport_ok:
            error = str(response.error or "Console invocation close outcome is unknown")
        elif message.get("ok") is not True:
            detail = message.get("error") if isinstance(message.get("error"), dict) else {}
            error = str(detail.get("message") or response.error or "Console invocation close failed")
        if error is None:
            result = message.get("result") if isinstance(message.get("result"), dict) else {}
            if result.get("closed") is not True:
                # The engine found no parked invocation for this run (already
                # closed, drained, or its claim is gone): nothing was stopped.
                raise ConsoleTurnUnavailable("no_active_turn", "Session has no parked Console invocation to close")
            # Closed is final; whether its processes are gone is a second fact.
            reported_cleanup = str(result.get("cleanup") or "").strip()
            cleanup = reported_cleanup if reported_cleanup in INVOCATION_CLEANUP_OUTCOMES else None
            close_note = str(result.get("error_note") or "").strip()[:2000] or None
            if close_note:
                logger.warning(
                    "Console invocation %s closed (cleanup %s) with a note: %s",
                    result.get("invocation_id"),
                    cleanup or "unreported",
                    close_note,
                )
            await _record_invocation_close_from_reply(
                client,
                session_id=session_id,
                parked=parked,
                provider=provider,
                device_id=device_id,
                result=result,
                cleanup=cleanup,
            )
        return ConsoleTurnInterrupt(
            turn_id=UUID(str(parked["turn_id"])),
            run_id=run_id,
            dispatched=error is None,
            error=error,
            cleanup=cleanup,
            close_note=close_note,
        )
    if not turn.get("run_id"):
        raise ConsoleTurnUnavailable("no_active_turn", "Session has no active Console turn")

    provider = str(turn.get("provider") or "").strip()
    device_id = str(turn.get("device_id") or "").strip()
    run_id = UUID(str(turn["run_id"]))
    capability = f"{provider}.turn_interrupt"
    control = registry or get_machine_control_channel_registry()
    if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
        raise ConsoleTurnUnavailable("adapter_unavailable", f"Machine Agent does not advertise {capability}")
    response = await control.send_command(
        owner_id=owner_id,
        device_id=device_id,
        session_id=str(session_id),
        command_type=CONSOLE_TURN_INTERRUPT_COMMAND,
        payload={
            "provider": provider,
            "run_id": str(run_id),
            "turn_id": str(turn.get("turn_id") or ""),
            "thread_id": str(turn.get("thread_id") or ""),
        },
        command_id=f"{run_id}:interrupt",
        timeout_secs=CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS,
    )
    message = dict(response.message or {})
    error = None
    if not response.transport_ok:
        error = str(response.error or "Console turn interrupt outcome is unknown")
    elif message.get("ok") is not True:
        detail = message.get("error") if isinstance(message.get("error"), dict) else {}
        error = str(detail.get("message") or response.error or "Console turn interrupt failed")
    return ConsoleTurnInterrupt(
        turn_id=UUID(str(turn["turn_id"])),
        run_id=run_id,
        dispatched=error is None,
        error=error,
    )


@dataclass(frozen=True)
class ConsoleSteerTarget:
    turn_id: str
    run_id: str
    provider: str
    device_id: str


def console_provider_supports_steer(provider: str | None) -> bool:
    """Whether this provider's Console adapter can enter a running turn."""
    from zerg.provider_contract.managed_provider_contracts import contract_for_provider

    contract = contract_for_provider(provider)
    return bool(contract is not None and contract.machine_control_capability_for_operation("turn_steer"))


# Advertised by a Machine Agent whose Console turn steer delivers images. An
# older agent ignores `attachments` on the steer command and would enter the
# turn with the text alone, so images are only sent where this is advertised.
CONSOLE_STEER_ATTACHMENTS_CAPABILITY = "console.turn_steer_attachments"


async def console_steer_target(*, owner_id: int, session_id: UUID, registry=None, with_attachments: bool = False) -> ConsoleSteerTarget:
    """The running Console turn a steer would enter, or why there is none."""

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.machine_control_channel import capability_ready
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    client = get_catalogd_client()
    if client is None:
        raise ConsoleTurnUnavailable("catalog_unavailable", "Console turn catalog is unavailable")
    result = await client.call(
        "session.console.turn.current.v2",
        {"session_id": str(session_id), "owner_id": owner_id},
    )
    if result.get("found") is not True:
        raise ConsoleTurnUnavailable("session_not_found", "Console session was not found")
    turn = result.get("turn") if isinstance(result.get("turn"), dict) else None
    if turn is None or not turn.get("run_id") or turn.get("state") not in {"active", "draining"}:
        raise ConsoleTurnUnavailable("steer_requires_active_turn", "This session has no running turn to steer; nothing was sent.")
    provider = str(turn.get("provider") or "").strip()
    device_id = str(turn.get("device_id") or "").strip()
    if not console_provider_supports_steer(provider):
        raise ConsoleTurnUnavailable("steer_unsupported", f"{provider} Console cannot enter a running turn yet; nothing was sent.")
    control = registry or get_machine_control_channel_registry()
    capability = f"{provider}.turn_steer"
    if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
        raise ConsoleTurnUnavailable("adapter_unavailable", f"Machine Agent does not advertise {capability}")
    if with_attachments and not control.supports(owner_id=owner_id, device_id=device_id, capability=CONSOLE_STEER_ATTACHMENTS_CAPABILITY):
        raise ConsoleTurnUnavailable(
            "steer_attachments_unsupported",
            "This machine's Longhouse agent cannot add images to a running turn until it is updated; nothing was sent.",
        )
    return ConsoleSteerTarget(
        turn_id=str(turn.get("turn_id") or ""),
        run_id=str(turn["run_id"]),
        provider=provider,
        device_id=device_id,
    )


CONSOLE_ANSWER_PAUSE_COMMAND = "session.answer_pause"


@dataclass(frozen=True)
class ConsolePauseAnswer:
    """What the Machine Agent did with an answer to a Console turn's question.

    A failure is (code, message); `question_not_answerable` means the provider
    is no longer asking it.
    """

    pause_response: dict[str, object] | None = None
    failure: tuple[str, str] | None = None


async def answer_console_pause_request(
    *,
    owner_id: int,
    session_id: UUID,
    run_id: str | None,
    request_key: str,
    provider_request_id: str | None,
    decision: str,
    answers: dict[str, object] | None,
    content: object | None,
    message: str | None,
    command_id: str,
    registry=None,
) -> ConsolePauseAnswer:
    """Send an answer to the Machine Agent running the Console turn that asked."""

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.machine_control_channel import capability_ready
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    client = get_catalogd_client()
    if client is None:
        return ConsolePauseAnswer(failure=("catalog_unavailable", "Console turn catalog is unavailable"))
    result = await client.call(
        "session.console.turn.current.v2",
        {"session_id": str(session_id), "owner_id": owner_id},
    )
    turn = result.get("turn") if result.get("found") is True and isinstance(result.get("turn"), dict) else None
    if (
        turn is None
        or turn.get("state") not in {"active", "draining"}
        or not turn.get("run_id")
        or (run_id is not None and str(turn.get("run_id")) != str(run_id))
    ):
        return ConsolePauseAnswer(failure=("question_not_answerable", "The turn that asked this question has ended."))
    provider = str(turn.get("provider") or "").strip()
    device_id = str(turn.get("device_id") or "").strip()
    control = registry or get_machine_control_channel_registry()
    capability = f"{provider}.answer_pause"
    if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
        return ConsolePauseAnswer(failure=("adapter_unavailable", f"Machine Agent does not advertise {capability}"))
    payload: dict[str, object] = {
        "provider": provider,
        "run_id": str(turn["run_id"]),
        "request_key": request_key,
        "decision": decision,
    }
    if answers:
        payload["answers"] = dict(answers)
    if content is not None:
        payload["content"] = content
    if message:
        payload["message"] = message
    if provider_request_id:
        payload["provider_request_id"] = provider_request_id
    response = await control.send_command(
        owner_id=owner_id,
        device_id=device_id,
        session_id=str(session_id),
        command_type=CONSOLE_ANSWER_PAUSE_COMMAND,
        payload=payload,
        command_id=command_id,
        timeout_secs=CONSOLE_CONTROL_REPLY_TIMEOUT_SECONDS + 10,
    )
    if not response.transport_ok:
        return ConsolePauseAnswer(failure=("delivery_unknown", str(response.error or "Console answer outcome is unknown")))
    reply = dict(response.message or {})
    if reply.get("ok") is True:
        data = reply.get("result") if isinstance(reply.get("result"), dict) else {}
        pause_response = data.get("pause_response")
        return ConsolePauseAnswer(pause_response=dict(pause_response) if isinstance(pause_response, dict) else {})
    detail = reply.get("error") if isinstance(reply.get("error"), dict) else {}
    return ConsolePauseAnswer(
        failure=(
            str(detail.get("code") or "command_failed"),
            str(detail.get("message") or response.error or "Console answer failed"),
        )
    )


STEER_OUTCOME_STEERED = "steered"
STEER_OUTCOME_STARTED_NEW_TURN = "started_new_turn"


@dataclass(frozen=True)
class ConsoleSteerResult:
    """What a Console steer did: a failure, or how the text landed.

    Providers that refuse a steer once their turn ended (Codex, Claude, Pi, OMP)
    only ever land as `steered`. OpenCode's one prompt endpoint cannot refuse: sent
    after the turn ended it starts a turn of its own, and the Machine Agent says so
    (`started_new_turn`) from OpenCode's own message timestamps. A result from an
    engine that says nothing is `steered`, as it always was.
    """

    outcome: str = STEER_OUTCOME_STEERED
    failure: tuple[str, str] | None = None


async def steer_console_turn(
    target: ConsoleSteerTarget,
    *,
    owner_id: int,
    session_id: UUID,
    text: str,
    client_request_id: str,
    registry=None,
    attachments: list[dict] | None = None,
) -> ConsoleSteerResult:
    """Enter the running Console turn, or say what happened instead.

    A failure is (code, message); `delivery_unknown` means the Machine Agent may
    have taken it.
    """

    from zerg.services.machine_control_channel import get_machine_control_channel_registry
    from zerg.services.send_command_identity import console_steer_command_id

    control = registry or get_machine_control_channel_registry()
    response = await control.send_command(
        owner_id=owner_id,
        device_id=target.device_id,
        session_id=str(session_id),
        command_type=CONSOLE_TURN_STEER_COMMAND,
        payload={
            "provider": target.provider,
            "run_id": target.run_id,
            "turn_id": target.turn_id,
            "text": text,
            # The provider writes the steer with this id in it, so its
            # transcript row links to this send by identity, not by its words.
            "client_request_id": client_request_id,
            **({"attachments": attachments} if attachments else {}),
        },
        command_id=console_steer_command_id(target.run_id, client_request_id),
        timeout_secs=CONSOLE_STEER_REPLY_TIMEOUT_SECONDS,
    )
    if not response.transport_ok:
        return ConsoleSteerResult(failure=("delivery_unknown", str(response.error or "Console steer outcome is unknown")))
    message = dict(response.message or {})
    if message.get("ok") is True:
        result = message.get("result") if isinstance(message.get("result"), dict) else {}
        if result.get("outcome") == STEER_OUTCOME_STARTED_NEW_TURN:
            return ConsoleSteerResult(outcome=STEER_OUTCOME_STARTED_NEW_TURN)
        return ConsoleSteerResult()
    detail = message.get("error") if isinstance(message.get("error"), dict) else {}
    code = str(detail.get("code") or "steer_failed")
    if code == "steer_outcome_unknown":
        code = "delivery_unknown"
    return ConsoleSteerResult(failure=(code, str(detail.get("message") or response.error or "Console steer failed")))


_UNSET: Any = object()


async def enqueue_catalog_console_turn(
    *,
    owner_id: int,
    session_id: UUID,
    message: str,
    client_request_id: str,
    model: str | None = _UNSET,
    effort: str | None = _UNSET,
    report_id: UUID | None = None,
    attachments: list[dict] | None = None,
    attachments_digest: str | None = None,
    receipt_id: str | None = None,
    intent: str = "auto",
    async_accept: bool = False,
    registry=None,
) -> CatalogConsoleTurn:
    """Live-catalog equivalent of enqueue + claim + machine dispatch.

    ``model`` is an optional per-turn override. When omitted, catalogd resolves
    the turn against the thread's selected model at enqueue time.

    ``attachments`` are engine-facing blob refs stored on the turn so a FIFO
    or reconnect dispatch after a restart still carries them;
    ``attachments_digest`` is what an idempotent replay compares. A replay
    passes the digest without refs: the stored turn already has them.
    ``receipt_id`` lets the upload route persist attachment metadata against
    the exact receipt before this operation dispatches the turn.
    """

    if report_id is not None:
        try:
            read_manifest(str(report_id), owner_id=owner_id)
        except (FileNotFoundError, ValueError) as exc:
            raise ConsoleTurnUnavailable("report_not_found", "The staged bug report was not found") from exc

    from zerg.services.catalogd_supervisor import get_catalogd_client

    client = get_catalogd_client()
    accepted_wall_ms = int(time.time() * 1000)
    accepted_mono = time.monotonic()
    # Human-initiated turn writes do not belong under the 1.0 s hot-read budget:
    # on 2026-12-14 a 0.9 s transcript commit ahead of enqueue caused a 1.0 s
    # deadline timeout (503) while catalogd finished committing at 2.5 s.
    result = await client.call(
        "session.console.turn.enqueue.v2",
        {
            "turn": {
                "session_id": str(session_id),
                "owner_id": owner_id,
                "message": message,
                "client_request_id": client_request_id,
                "receipt_id": receipt_id,
                "report_id": str(report_id) if report_id is not None else None,
                "attachments": list(attachments or []),
                "attachments_digest": attachments_digest,
                "intent": intent,
                **({"model": model} if model is not _UNSET else {}),
                **({"effort": effort} if effort is not _UNSET else {}),
                "created_at": datetime.now(timezone.utc).isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )
    if result.get("found") is not True:
        raise ConsoleTurnUnavailable("session_not_found", "Console session was not found")
    if result.get("invalid_effort"):
        raise ConsoleTurnUnavailable("invalid_effort", str(result["invalid_effort"]))
    if result.get("idempotency_conflict") is True:
        raise ConsoleTurnConflict("client_request_id was reused with different text or attachments")
    if result.get("report_conflict") is True:
        raise ConsoleTurnUnavailable(
            "report_in_progress",
            "This report is already being handled by another Console session.",
        )
    if result.get("unavailable"):
        reason = str(result["unavailable"])
        message_by_reason = {
            "native_thread_ambiguous": "Several sessions point to this conversation. Longhouse cannot tell which one to continue.",
            "execution_owner_conflict": "This session already has a live terminal run. Exit or stop it before sending a Console turn.",
            "native_thread_missing": "This session has no recorded native provider thread to resume in Console.",
        }
        raise ConsoleTurnUnavailable(
            reason,
            message_by_reason.get(reason, "Console execution target is unavailable"),
        )
    turn = dict(result.get("turn") or {})
    turn_id = UUID(str(turn["turn_id"]))
    run_id = UUID(str(turn["run_id"])) if turn.get("run_id") else None
    stored_receipt_id = UUID(str(turn["receipt_id"])) if turn.get("receipt_id") else None
    state = str(turn.get("state") or "queued")
    if result.get("created") is True and state == SESSION_TURN_STATE_QUEUED:
        # A queued turn writes only its receipt: no provider frame, runtime
        # change or transcript event follows until the running turn ends, so
        # a viewer on a healthy stream never learned another sender queued it.
        from zerg.services.session_pubsub import publish_session_input_queued

        publish_session_input_queued(session_id=str(session_id), source="console_turn_queued")
    if result.get("created") is True and state == SESSION_TURN_STATE_STARTING:
        # A turn that starts at once is served as "Starting" from this commit,
        # and nothing else is published until the provider's first event: about
        # 1 s for OMP (measured 2026-11-12), longer on a cold start. The sender
        # refetches on its own; every other viewer kept the previous state.
        from zerg.services.session_pubsub import publish_session_runtime_update

        publish_session_runtime_update(
            session_id=str(session_id),
            provider=str(turn.get("provider") or "") or None,
            source="console_turn_starting",
        )
    if state == SESSION_TURN_STATE_QUEUED:
        # A follow-up is the first reliable opportunity to recover a current
        # starting turn while the Machine Agent remains connected. Rebuild the
        # full dispatch payload from catalogd's receipt/thread projection and
        # replay its stable run_id; the engine claim registry makes this safe.
        try:
            current_result = await client.call(
                "session.console.turn.current.v2",
                {"session_id": str(session_id), "owner_id": owner_id},
            )
            current_turn = current_result.get("turn")
            if isinstance(current_turn, dict) and current_turn.get("state") == SESSION_TURN_STATE_STARTING and current_turn.get("run_id"):
                await dispatch_catalog_claimed_turn(
                    owner_id=owner_id,
                    turn=current_turn,
                    client=client,
                    registry=registry,
                )
        except Exception:  # noqa: BLE001
            # The queued turn is already durable. A failed best-effort replay
            # must not turn a successful enqueue into a request error.
            logger.exception(
                "Failed to replay current starting Console turn after enqueue session=%s",
                session_id,
            )
    if state != SESSION_TURN_STATE_STARTING or run_id is None:
        # Replay surfaces a launch failure, which dispatch records with an
        # error_code. A run that launched and later ended cancelled or failed
        # also stores its terminal state in `error` (runtime.py), but that is
        # the run's outcome, not a failed start: returning it here made every
        # idempotent replay of an interrupted turn answer 502
        # provider_launch_failed/run_cancelled instead of state=cancelled.
        error_code = str(turn.get("error_code") or "") or None
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state=state,
            created=bool(result.get("created")),
            receipt_id=stored_receipt_id,
            error_code=error_code,
            error=(str(turn.get("error") or "") or None) if error_code else None,
            is_fresh=bool(turn.get("is_fresh", True)),
            origin=str(turn.get("origin") or "user"),
        )
    try:
        return await _dispatch_committed_turn(
            client=client,
            registry=registry,
            owner_id=owner_id,
            session_id=session_id,
            message=message,
            client_request_id=client_request_id,
            async_accept=async_accept,
            turn=turn,
            turn_id=turn_id,
            run_id=run_id,
            receipt_id=stored_receipt_id,
            created=bool(result.get("created")),
            accepted_wall_ms=accepted_wall_ms,
            accepted_mono=accepted_mono,
        )
    except Exception:  # noqa: BLE001 - the turn is already stored
        # The turn row is committed as `starting`; what failed is writing the
        # machine's answer (a drain closed the catalog under this request, the
        # catalog was busy). Answering "could not confirm this was saved"
        # (input_receipt_unknown) about a stored turn sent people to Retry.
        # `starting` is what the catalog holds; the successor's reconcile
        # re-dispatches the same run_id and the engine joins it.
        logger.exception("Console turn %s is stored but its start outcome was not recorded", turn_id)
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state=SESSION_TURN_STATE_STARTING,
            created=bool(result.get("created")),
            receipt_id=stored_receipt_id,
            is_fresh=bool(turn.get("is_fresh", True)),
            origin=str(turn.get("origin") or "user"),
        )


def _finish_abandoned_turn_start(task: asyncio.Task) -> None:
    _BACKGROUND_DISPATCH_TASKS.discard(task)
    if not task.cancelled():
        task.exception()


async def _turn_start_reply_unless_drained(
    send: Coroutine[Any, Any, MachineControlCommandResponse],
) -> MachineControlCommandResponse | None:
    """The machine's turn-start reply, or None once a drain closes writes first.

    The drain waits for every admitted request, and this one would hold it until
    the machine answered (7.7 s on a canary deploy, up to the reply timeout),
    then fail to record the answer in the closed catalog. The turn row is already
    committed as `starting`, so the request stops waiting and says so; the
    successor's reconcile re-sends the same run_id and the engine joins the run
    it may already have started. The send keeps running until the machine
    answers or times out, so its pending entry is cleaned up as usual; nothing
    reads its result.
    """
    from zerg.services.runtime_admission import runtime_admission

    send_task = asyncio.ensure_future(send)
    drained = asyncio.ensure_future(runtime_admission().wait_until_writes_close())
    try:
        await asyncio.wait({send_task, drained}, return_when=asyncio.FIRST_COMPLETED)
    except asyncio.CancelledError:
        send_task.cancel()
        raise
    finally:
        drained.cancel()
    if send_task.done():
        return send_task.result()
    _BACKGROUND_DISPATCH_TASKS.add(send_task)
    send_task.add_done_callback(_finish_abandoned_turn_start)
    return None


def schedule_claimed_turn(*, owner_id: int, turn: dict[str, object], client, registry=None) -> None:
    """The starting turn is durable. Reconciliation can retry the same run ID after interruption."""

    async def dispatch() -> None:
        try:
            await dispatch_catalog_claimed_turn(owner_id=owner_id, turn=turn, client=client, registry=registry)
        except Exception:
            logger.exception("Background Console turn dispatch failed run=%s", turn.get("run_id"))

    task = asyncio.create_task(dispatch(), name=f"console-turn-dispatch-{turn['run_id']}")
    _BACKGROUND_DISPATCH_TASKS.add(task)
    task.add_done_callback(_BACKGROUND_DISPATCH_TASKS.discard)


async def _dispatch_committed_turn(
    *,
    client,
    registry,
    owner_id: int,
    session_id: UUID,
    message: str,
    client_request_id: str,
    async_accept: bool,
    turn: dict,
    turn_id: UUID,
    run_id: UUID,
    receipt_id: UUID | None,
    created: bool,
    accepted_wall_ms: int,
    accepted_mono: float,
) -> CatalogConsoleTurn:
    """Start a committed `starting` turn on its machine and record the answer."""
    from zerg.services.machine_control_channel import capability_ready
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    control = registry or get_machine_control_channel_registry()
    provider = str(turn["provider"])
    device_id = str(turn["device_id"])
    capability = f"{provider}.turn_start"
    error_code = None
    error = None
    if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
        error_code = "adapter_unavailable"
        error = f"Machine Agent does not advertise {capability}"
    elif async_accept:
        schedule_claimed_turn(owner_id=owner_id, turn=turn, client=client, registry=control)
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state=SESSION_TURN_STATE_STARTING,
            created=created,
            receipt_id=receipt_id,
            error_code=None,
            error=None,
            is_fresh=bool(turn.get("is_fresh", True)),
            origin=str(turn.get("origin") or "user"),
        )
    else:
        dispatch_wall_ms = int(time.time() * 1000)
        payload = {
            "run_id": str(run_id),
            "thread_id": str(turn["thread_id"]),
            "turn_id": str(turn_id),
            "client_request_id": str(turn.get("client_request_id") or client_request_id),
            "provider": provider,
            "cwd": str(turn["cwd"]),
            "message": str(turn.get("message") or message),
            "launch_actor": "user",
            "launch_surface": "console",
            "server_accepted_at_ms": accepted_wall_ms,
            "server_dispatched_at_ms": dispatch_wall_ms,
            **dict(turn.get("provider_config") or {}),
        }
        origin = str(turn.get("origin") or "user")
        payload["origin"] = origin
        if origin == "wake":
            payload["wake_id"] = str(turn.get("wake_id") or "")
            payload["invocation_id"] = str(turn.get("invocation_id") or "")
            # The wake's own description ("Monitor event: ..."). No adapter
            # writes it as input -- a wake binds a run to a response the
            # provider already started -- but released Machine Agents reject a
            # turn start without a message.
            payload["message"] = str(turn.get("message") or "") or WAKE_FALLBACK_MESSAGE
        if turn.get("report_id"):
            payload["report_id"] = str(turn["report_id"])
        if turn.get("attachments"):
            payload["attachments"] = list(turn["attachments"])
        if turn.get("resume_provider_thread_id"):
            payload["resume_provider_thread_id"] = turn["resume_provider_thread_id"]
        if turn.get("resume_session_file"):
            payload["resume_session_file"] = turn["resume_session_file"]
        if turn.get("fork_from_provider_thread_id"):
            payload["fork_from_provider_thread_id"] = turn["fork_from_provider_thread_id"]
        if turn.get("fork_from_session_id"):
            payload["fork_from_session_id"] = str(turn["fork_from_session_id"])
        if turn.get("provider_prompt_prefix"):
            payload["provider_prompt_prefix"] = str(turn["provider_prompt_prefix"])
        logger.info(
            "console_latency stage=command_dispatch session=%s turn=%s run=%s request=%s provider=%s device=%s accepted_elapsed_ms=%d",
            session_id,
            turn_id,
            run_id,
            payload["client_request_id"],
            provider,
            device_id,
            int((time.monotonic() - accepted_mono) * 1000),
        )
        command_started = time.monotonic()
        reply = await _turn_start_reply_unless_drained(
            control.send_command(
                owner_id=owner_id,
                device_id=device_id,
                session_id=str(session_id),
                command_type=CONSOLE_TURN_START_COMMAND,
                payload=payload,
                command_id=str(run_id),
                timeout_secs=console_turn_start_reply_timeout_seconds(provider, has_fork_stage=bool(turn.get("fork_from_session_id"))),
            )
        )
        if reply is None:
            logger.info(
                "console_latency stage=command_left_for_successor session=%s turn=%s run=%s request=%s command_ms=%d",
                session_id,
                turn_id,
                run_id,
                payload["client_request_id"],
                int((time.monotonic() - command_started) * 1000),
            )
            return CatalogConsoleTurn(
                turn_id=turn_id,
                run_id=run_id,
                state=SESSION_TURN_STATE_STARTING,
                created=created,
                receipt_id=receipt_id,
                is_fresh=bool(turn.get("is_fresh", True)),
                origin=str(turn.get("origin") or "user"),
            )
        response = reply
        response_message = dict(response.message or {})
        detail = response_message.get("error") if isinstance(response_message.get("error"), dict) else {}
        response_error_code = str(detail.get("code") or "").strip() or None
        logger.info(
            "console_latency stage=command_response session=%s turn=%s run=%s request=%s transport_ok=%s command_ok=%s error_code=%s command_ms=%d total_ms=%d",
            session_id,
            turn_id,
            run_id,
            payload["client_request_id"],
            response.transport_ok,
            response_message.get("ok"),
            response_error_code,
            int((time.monotonic() - command_started) * 1000),
            int((time.monotonic() - accepted_mono) * 1000),
        )
        if not response.transport_ok:
            error = str(response.error or "Console turn dispatch outcome is unknown")
            update_result = await _mark_catalog_start_outcome_unknown(
                client,
                owner_id=owner_id,
                turn_id=turn_id,
                run_id=run_id,
                session_id=UUID(str(turn["session_id"])),
                thread_id=UUID(str(turn["thread_id"])),
                provider=provider,
                device_id=device_id,
                error=error,
                updated_at=str(turn.get("updated_at") or ""),
            )
            persisted_turn = dict(update_result.get("turn") or {})
            persisted_state = str(persisted_turn.get("state") or SESSION_TURN_STATE_STARTING)
            if update_result.get("applied") is False:
                return CatalogConsoleTurn(
                    turn_id=turn_id,
                    run_id=run_id,
                    state=persisted_state,
                    created=created,
                    receipt_id=receipt_id,
                    error=str(persisted_turn.get("error") or "") or None,
                )
            return CatalogConsoleTurn(
                turn_id=turn_id,
                run_id=run_id,
                state=persisted_state,
                created=created,
                receipt_id=receipt_id,
                error_code="turn_start_outcome_unknown",
                error=error,
            )
        if response_message.get("ok") is not True:
            error_code = response_error_code or "provider_launch_failed"
            error = str(detail.get("message") or response.error or "Console turn dispatch failed")
            if error_code == "provider_launch_failed":
                from zerg.services.provider_failure import classify_launch_failure

                error_code = classify_launch_failure(error) or error_code
            if error_code in {
                "turn_start_ambiguous",
                "turn_start_outcome_unknown",
                "attachment_stage_outcome_unknown",
            }:
                update_result = await _mark_catalog_start_outcome_unknown(
                    client,
                    owner_id=owner_id,
                    turn_id=turn_id,
                    run_id=run_id,
                    session_id=UUID(str(turn["session_id"])),
                    thread_id=UUID(str(turn["thread_id"])),
                    provider=provider,
                    device_id=device_id,
                    error=error,
                    error_code=error_code,
                    updated_at=str(turn.get("updated_at") or ""),
                )
                persisted_turn = dict(update_result.get("turn") or {})
                persisted_state = str(persisted_turn.get("state") or SESSION_TURN_STATE_STARTING)
                return CatalogConsoleTurn(
                    turn_id=turn_id,
                    run_id=run_id,
                    state=persisted_state,
                    created=created,
                    receipt_id=receipt_id,
                    error_code=error_code,
                    error=error,
                )
        else:
            await _persist_native_binding_result(client, turn=turn, response_message=response_message)

    state = SESSION_TURN_STATE_FAILED if error else SESSION_TURN_STATE_ACTIVE
    update_result = await client.call(
        "session.console.turn.update.v2",
        {
            "turn": {
                "turn_id": str(turn_id),
                "run_id": str(run_id),
                "owner_id": owner_id,
                "session_id": str(turn["session_id"]),
                "thread_id": str(turn["thread_id"]),
                "provider": provider,
                "device_id": device_id,
                "state": state,
                "expected_state": SESSION_TURN_STATE_STARTING,
                "error_code": error_code,
                "error": error,
                "updated_at": datetime.now(timezone.utc).isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )
    persisted_turn = dict(update_result.get("turn") or {})
    state = str(persisted_turn.get("state") or state)
    if update_result.get("applied") is False:
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state=state,
            created=created,
            receipt_id=receipt_id,
            error=str(persisted_turn.get("error") or "") or None,
        )
    next_turn = update_result.get("next_turn")
    if isinstance(next_turn, dict):
        await dispatch_catalog_claimed_turn(
            owner_id=owner_id,
            turn=next_turn,
            client=client,
            registry=control,
        )
    return CatalogConsoleTurn(
        turn_id=turn_id,
        run_id=run_id,
        state=state,
        created=created,
        receipt_id=receipt_id,
        error_code=error_code,
        error=error,
        origin=str(turn.get("origin") or "user"),
    )


@dataclass(frozen=True)
class CreatedBranch:
    """One branch, its first turn, and whether this call created it."""

    session_id: UUID
    thread_id: UUID
    turn_id: UUID
    run_id: UUID | None
    state: str
    created: bool


async def create_branch_with_first_turn(
    *,
    owner_id: int,
    parent_session_id: UUID,
    message: str,
    client_request_id: str,
    display_name: str | None = None,
    launch_surface: str = "console",
    client=None,
    registry=None,
) -> CreatedBranch:
    """Create a branch and send its first turn.

    The catalog mutation is atomic; the dispatch that follows is not, because
    the Machine Agent is reached over the wire after commit. A send failure
    therefore leaves a real branch whose first turn records the error, which is
    what the caller should surface -- the session exists and the user can see
    it, so raising would hide something that was genuinely created.
    """

    from zerg.services.catalogd_supervisor import get_catalogd_client

    catalog = client or get_catalogd_client()
    if catalog is None:
        raise ConsoleTurnUnavailable("catalog_unavailable", "Console turn catalog is unavailable")

    now = datetime.now(timezone.utc)
    result = await catalog.call(
        "session.branch.create.v2",
        {
            "branch": {
                "parent_session_id": str(parent_session_id),
                "session_id": str(uuid4()),
                "thread_id": str(uuid4()),
                "owner_id": int(owner_id),
                "message": message,
                "client_request_id": client_request_id,
                "display_name": display_name,
                "launch_surface": launch_surface,
                "created_at": now.isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )
    if result.get("found") is not True:
        raise ConsoleTurnUnavailable("session_not_found", "Parent session was not found")
    if result.get("idempotency_conflict") is True:
        raise ConsoleTurnConflict("client_request_id was reused with different text")
    if result.get("unavailable"):
        raise ConsoleTurnUnavailable(str(result["unavailable"]), "Branch execution target is unavailable")

    turn = dict(result.get("turn") or {})
    created = bool(result.get("created"))
    child_session_id = UUID(str(result["session_id"]))
    child_thread_id = UUID(str(result["thread_id"]))
    turn_id = UUID(str(turn["turn_id"]))
    run_id = UUID(str(turn["run_id"])) if turn.get("run_id") else None

    # A replay already dispatched; re-sending would start the provider twice for
    # one request id.
    if not created or run_id is None:
        return CreatedBranch(
            session_id=child_session_id,
            thread_id=child_thread_id,
            turn_id=turn_id,
            run_id=run_id,
            state=str(turn.get("state") or "queued"),
            created=created,
        )

    dispatched = await dispatch_catalog_claimed_turn(owner_id=owner_id, turn=turn, client=catalog, registry=registry)
    return CreatedBranch(
        session_id=child_session_id,
        thread_id=child_thread_id,
        turn_id=dispatched.turn_id,
        run_id=dispatched.run_id,
        state=dispatched.state,
        created=True,
    )


async def dispatch_catalog_claimed_turn(
    *,
    owner_id: int,
    turn: dict[str, object],
    client=None,
    registry=None,
) -> CatalogConsoleTurn:
    """Dispatch a turn already claimed by catalogd, used for FIFO wakeups."""

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.machine_control_channel import capability_ready
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    turn_id = UUID(str(turn["turn_id"]))
    run_id = UUID(str(turn["run_id"]))
    session_id = UUID(str(turn["session_id"]))
    receipt_id = UUID(str(turn["receipt_id"])) if turn.get("receipt_id") else None
    provider = str(turn["provider"])
    device_id = str(turn["device_id"])
    origin = str(turn.get("origin") or "user")
    control = registry or get_machine_control_channel_registry()
    catalog = client or get_catalogd_client()
    if catalog is None:
        raise ConsoleTurnUnavailable("catalog_unavailable", "Console turn catalog is unavailable")
    capability = f"{provider}.turn_start"
    error_code = None
    error = None
    replayed_terminal_state = None
    if not await capability_ready(control, owner_id=owner_id, device_id=device_id, capability=capability):
        error_code = "adapter_unavailable"
        error = f"Machine Agent does not advertise {capability}"
    else:
        payload = {
            "run_id": str(run_id),
            "thread_id": str(turn["thread_id"]),
            "turn_id": str(turn_id),
            "client_request_id": str(turn.get("client_request_id") or ""),
            "provider": provider,
            "cwd": str(turn["cwd"]),
            "message": str(turn.get("message") or ""),
            "launch_actor": "user",
            "launch_surface": "console",
            **dict(turn.get("provider_config") or {}),
        }
        payload["origin"] = origin
        if origin == "wake":
            # A provider wake is not one of the launch actors; omit that
            # session-launch provenance from the turn command.
            payload.pop("launch_actor")
            payload["wake_id"] = str(turn.get("wake_id") or "")
            payload["invocation_id"] = str(turn.get("invocation_id") or "")
            payload["message"] = str(turn.get("message") or "") or WAKE_FALLBACK_MESSAGE
        if turn.get("report_id"):
            payload["report_id"] = str(turn["report_id"])
        if turn.get("attachments"):
            payload["attachments"] = list(turn["attachments"])
        if turn.get("resume_provider_thread_id"):
            payload["resume_provider_thread_id"] = turn["resume_provider_thread_id"]
        if turn.get("resume_session_file"):
            payload["resume_session_file"] = turn["resume_session_file"]
        if turn.get("fork_from_provider_thread_id"):
            payload["fork_from_provider_thread_id"] = turn["fork_from_provider_thread_id"]
        if turn.get("fork_from_session_id"):
            payload["fork_from_session_id"] = str(turn["fork_from_session_id"])
        if turn.get("provider_prompt_prefix"):
            payload["provider_prompt_prefix"] = str(turn["provider_prompt_prefix"])
        response = await control.send_command(
            owner_id=owner_id,
            device_id=device_id,
            session_id=str(session_id),
            command_type=CONSOLE_TURN_START_COMMAND,
            payload=payload,
            command_id=str(run_id),
            timeout_secs=console_turn_start_reply_timeout_seconds(provider, has_fork_stage=bool(turn.get("fork_from_session_id"))),
        )
        message = dict(response.message or {})
        if not response.transport_ok:
            error = str(response.error or "Console turn dispatch outcome is unknown")
            update_result = await _mark_catalog_start_outcome_unknown(
                catalog,
                owner_id=owner_id,
                turn_id=turn_id,
                run_id=run_id,
                session_id=session_id,
                thread_id=UUID(str(turn["thread_id"])),
                provider=provider,
                device_id=device_id,
                error=error,
                updated_at=str(turn.get("updated_at") or ""),
            )
            persisted_turn = dict(update_result.get("turn") or {})
            persisted_state = str(persisted_turn.get("state") or SESSION_TURN_STATE_STARTING)
            if update_result.get("applied") is False:
                return CatalogConsoleTurn(
                    turn_id=turn_id,
                    run_id=run_id,
                    state=persisted_state,
                    created=True,
                    receipt_id=receipt_id,
                    error=str(persisted_turn.get("error") or "") or None,
                    origin=origin,
                )
            return CatalogConsoleTurn(
                turn_id=turn_id,
                run_id=run_id,
                state=persisted_state,
                created=True,
                receipt_id=receipt_id,
                error_code="turn_start_outcome_unknown",
                error=error,
                origin=origin,
            )
        if message.get("ok") is not True:
            detail = message.get("error") if isinstance(message.get("error"), dict) else {}
            error_code = str(detail.get("code") or "provider_launch_failed")
            error = str(detail.get("message") or response.error or "Console turn dispatch failed")
            if error_code == "provider_launch_failed":
                from zerg.services.provider_failure import classify_launch_failure

                error_code = classify_launch_failure(error) or error_code
            if error_code in {
                "turn_start_ambiguous",
                "turn_start_outcome_unknown",
                "attachment_stage_outcome_unknown",
            }:
                update_result = await _mark_catalog_start_outcome_unknown(
                    catalog,
                    owner_id=owner_id,
                    turn_id=turn_id,
                    run_id=run_id,
                    session_id=session_id,
                    thread_id=UUID(str(turn["thread_id"])),
                    provider=provider,
                    device_id=device_id,
                    error=error,
                    error_code=error_code,
                    updated_at=str(turn.get("updated_at") or ""),
                )
                persisted_turn = dict(update_result.get("turn") or {})
                persisted_state = str(persisted_turn.get("state") or SESSION_TURN_STATE_STARTING)
                return CatalogConsoleTurn(
                    turn_id=turn_id,
                    run_id=run_id,
                    state=persisted_state,
                    created=True,
                    receipt_id=receipt_id,
                    error_code=error_code,
                    error=error,
                    origin=origin,
                )
        else:
            result_payload = message.get("result") if isinstance(message.get("result"), dict) else {}
            terminal_state = result_payload.get("terminal_state")
            if terminal_state in {"run_completed", "run_failed", "run_cancelled"}:
                replayed_terminal_state = {
                    "run_completed": SESSION_TURN_STATE_COMPLETED,
                    "run_failed": SESSION_TURN_STATE_FAILED,
                    "run_cancelled": SESSION_TURN_STATE_CANCELLED,
                }[terminal_state]
                error_code, error = console_terminal_failure(
                    terminal_state,
                    result_payload.get("terminal_reason"),
                    result_payload.get("stderr_tail"),
                    provider,
                )
            else:
                await _persist_native_binding_result(catalog, turn=turn, response_message=message)
    state = replayed_terminal_state or (SESSION_TURN_STATE_FAILED if error else SESSION_TURN_STATE_ACTIVE)
    update_result = await catalog.call(
        "session.console.turn.update.v2",
        {
            "turn": {
                "turn_id": str(turn_id),
                "run_id": str(run_id),
                "owner_id": owner_id,
                "session_id": str(session_id),
                "thread_id": str(turn["thread_id"]),
                "provider": provider,
                "device_id": device_id,
                "state": state,
                "expected_state": SESSION_TURN_STATE_STARTING,
                "error_code": error_code,
                "error": error,
                "updated_at": datetime.now(timezone.utc).isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )
    persisted_turn = dict(update_result.get("turn") or {})
    state = str(persisted_turn.get("state") or state)
    if update_result.get("applied") is False:
        return CatalogConsoleTurn(
            turn_id=turn_id,
            run_id=run_id,
            state=state,
            created=True,
            receipt_id=receipt_id,
            error=str(persisted_turn.get("error") or "") or None,
            origin=origin,
        )
    next_turn = update_result.get("next_turn")
    if isinstance(next_turn, dict):
        await dispatch_catalog_claimed_turn(
            owner_id=owner_id,
            turn=next_turn,
            client=catalog,
            registry=control,
        )
    return CatalogConsoleTurn(
        turn_id=turn_id,
        run_id=run_id,
        state=state,
        created=True,
        receipt_id=receipt_id,
        error_code=error_code,
        error=error,
        origin=origin,
    )


def _console_turn_is_expired(turn: dict[str, object], *, now: datetime | None = None) -> bool:
    # `updated_at` is the start of the current lifecycle state. A queued turn
    # can wait arbitrarily long before catalogd claims it; using `created_at`
    # would expire a freshly claimed turn immediately after a long FIFO wait.
    raw_started_at = turn.get("updated_at") or turn.get("created_at")
    if isinstance(raw_started_at, datetime):
        started_at = raw_started_at
    else:
        try:
            started_at = datetime.fromisoformat(str(raw_started_at).replace("Z", "+00:00"))
        except (TypeError, ValueError):
            return False
    if started_at.tzinfo is None:
        started_at = started_at.replace(tzinfo=timezone.utc)
    current = now or datetime.now(timezone.utc)
    return (current - started_at).total_seconds() > CONSOLE_STARTING_TTL_SECONDS


async def reconcile_starting_console_turns_for_device(
    db: Session | None,
    *,
    owner_id: int,
    device_id: str,
    registry=None,
) -> list[CatalogConsoleTurn | ConsoleTurnDispatch]:
    """Replay ambiguous dispatches after a Machine Agent reconnects.

    The stable run_id is also the machine command_id. The Machine Agent's
    durable claim registry therefore returns the existing launch outcome
    instead of spawning a second provider invocation.
    """

    from zerg.services.catalogd_supervisor import get_catalogd_client
    from zerg.services.machine_control_channel import get_machine_control_channel_registry

    control = registry or get_machine_control_channel_registry()
    catalog = get_catalogd_client()
    if catalog is None:
        raise ConsoleTurnUnavailable("catalog_unavailable", "Console turn catalog is unavailable")
    result = await catalog.call(
        "session.console.turn.starting_for_device.v2",
        {"owner_id": owner_id, "device_id": device_id},
    )
    turns = result.get("turns") if isinstance(result.get("turns"), list) else []
    reconciled: list[CatalogConsoleTurn | ConsoleTurnDispatch] = []
    for turn in turns:
        if not isinstance(turn, dict):
            continue
        capability = f"{turn.get('provider')}.turn_start"
        supports_turn_start = control.supports(
            owner_id=owner_id,
            device_id=device_id,
            capability=capability,
        )
        # Ask a capable Machine Agent to replay the durable run before applying
        # the timeout. A provider may already be running while the host's
        # original response is still unknown.
        if not supports_turn_start and _console_turn_is_expired(turn):
            error = f"Console turn {turn['run_id']} stayed in starting state for {CONSOLE_STARTING_TTL_SECONDS}s without a proven launch"
            update_result = await _mark_catalog_start_failed(
                catalog,
                owner_id=owner_id,
                turn_id=UUID(str(turn["turn_id"])),
                run_id=UUID(str(turn["run_id"])),
                session_id=UUID(str(turn["session_id"])),
                thread_id=UUID(str(turn["thread_id"])),
                provider=str(turn["provider"]),
                device_id=device_id,
                error=error,
            )
            persisted_turn = dict(update_result.get("turn") or {})
            reconciled.append(
                CatalogConsoleTurn(
                    turn_id=UUID(str(turn["turn_id"])),
                    run_id=UUID(str(turn["run_id"])),
                    state=str(persisted_turn.get("state") or SESSION_TURN_STATE_FAILED),
                    created=False,
                    error_code="turn_start_timeout",
                    error=error,
                )
            )
            continue
        if not supports_turn_start:
            error = f"Machine Agent reconnected without advertising {capability}; launch outcome remains unknown"
            update_result = await _mark_catalog_start_outcome_unknown(
                catalog,
                owner_id=owner_id,
                turn_id=UUID(str(turn["turn_id"])),
                run_id=UUID(str(turn["run_id"])),
                session_id=UUID(str(turn["session_id"])),
                thread_id=UUID(str(turn["thread_id"])),
                provider=str(turn["provider"]),
                device_id=device_id,
                error=error,
                updated_at=str(turn.get("updated_at") or ""),
            )
            persisted_turn = dict(update_result.get("turn") or {})
            applied = update_result.get("applied") is not False
            reconciled.append(
                CatalogConsoleTurn(
                    turn_id=UUID(str(turn["turn_id"])),
                    run_id=UUID(str(turn["run_id"])),
                    state=str(persisted_turn.get("state") or SESSION_TURN_STATE_STARTING),
                    created=False,
                    error_code="turn_start_outcome_unknown" if applied else None,
                    error=error if applied else (str(persisted_turn.get("error") or "") or None),
                )
            )
            continue
        outcome = await dispatch_catalog_claimed_turn(
            owner_id=owner_id,
            turn=turn,
            client=catalog,
            registry=control,
        )
        # The engine stages images before it claims the run, so a turn that
        # still cannot stage them after the TTL never started. Fail it so the
        # session is usable again; other ambiguous codes may be running.
        if outcome.error_code == "attachment_stage_outcome_unknown" and _console_turn_is_expired(turn):
            error = f"Images could not be copied to the machine for {CONSOLE_STARTING_TTL_SECONDS}s: {outcome.error}"
            update_result = await _mark_catalog_start_failed(
                catalog,
                owner_id=owner_id,
                turn_id=UUID(str(turn["turn_id"])),
                run_id=UUID(str(turn["run_id"])),
                session_id=UUID(str(turn["session_id"])),
                thread_id=UUID(str(turn["thread_id"])),
                provider=str(turn["provider"]),
                device_id=device_id,
                error=error,
            )
            persisted_turn = dict(update_result.get("turn") or {})
            next_turn = update_result.get("next_turn")
            if isinstance(next_turn, dict):
                await dispatch_catalog_claimed_turn(
                    owner_id=owner_id,
                    turn=next_turn,
                    client=catalog,
                    registry=control,
                )
            outcome = CatalogConsoleTurn(
                turn_id=outcome.turn_id,
                run_id=outcome.run_id,
                state=str(persisted_turn.get("state") or SESSION_TURN_STATE_FAILED),
                created=False,
                receipt_id=outcome.receipt_id,
                error_code="turn_start_timeout",
                error=error,
            )
        reconciled.append(outcome)
    return reconciled


async def _mark_catalog_start_outcome_unknown(
    catalog,
    *,
    owner_id: int,
    turn_id: UUID,
    run_id: UUID,
    session_id: UUID,
    thread_id: UUID,
    provider: str,
    device_id: str,
    error: str,
    error_code: str = "turn_start_outcome_unknown",
    updated_at: str | None = None,
) -> dict[str, object]:
    return await catalog.call(
        "session.console.turn.update.v2",
        {
            "turn": {
                "turn_id": str(turn_id),
                "run_id": str(run_id),
                "owner_id": owner_id,
                "session_id": str(session_id),
                "thread_id": str(thread_id),
                "provider": provider,
                "device_id": device_id,
                "state": SESSION_TURN_STATE_STARTING,
                "expected_state": SESSION_TURN_STATE_STARTING,
                "error_code": error_code,
                "error": error,
                "updated_at": updated_at or datetime.now(timezone.utc).isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )


async def _mark_catalog_start_failed(
    catalog,
    *,
    owner_id: int,
    turn_id: UUID,
    run_id: UUID,
    session_id: UUID,
    thread_id: UUID,
    provider: str,
    device_id: str,
    error: str,
) -> dict[str, object]:
    return await catalog.call(
        "session.console.turn.update.v2",
        {
            "turn": {
                "turn_id": str(turn_id),
                "run_id": str(run_id),
                "owner_id": owner_id,
                "session_id": str(session_id),
                "thread_id": str(thread_id),
                "provider": provider,
                "device_id": device_id,
                "state": SESSION_TURN_STATE_FAILED,
                "expected_state": SESSION_TURN_STATE_STARTING,
                "error_code": "turn_start_timeout",
                "error": error,
                "updated_at": datetime.now(timezone.utc).isoformat(),
            }
        },
        timeout_seconds=MANAGED_LAUNCH_CATALOG_TIMEOUT_SECONDS,
    )
