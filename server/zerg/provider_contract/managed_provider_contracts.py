"""Executable managed-provider control contracts.

This registry is intentionally small. It centralizes what each provider can
truthfully support today without pretending the provider mechanics are generic.
Provider-specific launch/control code still owns how an operation runs.
"""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from dataclasses import field
from typing import Any

from zerg.provider_contract.managed_provider_contract_manifest import MACHINE_CONTROL_SUPPORT_OPERATION_BY_SUFFIX
from zerg.provider_contract.managed_provider_contract_manifest import managed_provider_contract_items
from zerg.provider_contract.managed_provider_contract_manifest import managed_provider_contract_manifest

COMMAND_INTERRUPT = "session.interrupt"
COMMAND_SEND_TEXT = "session.send_text"
COMMAND_STEER_TEXT = "session.steer_text"
COMMAND_ANSWER_PAUSE = "session.answer_pause"
COMMAND_TERMINATE = "session.terminate"
COMMAND_TURN_START = "session.turn.start"
COMMAND_TURN_INTERRUPT = "session.turn.interrupt"
COMMAND_TURN_STEER = "session.turn.steer"

_MACHINE_CONTROL_SUFFIX_BY_COMMAND = {
    COMMAND_SEND_TEXT: "send",
    COMMAND_INTERRUPT: "interrupt",
    COMMAND_STEER_TEXT: "steer",
    COMMAND_ANSWER_PAUSE: "answer_pause",
    COMMAND_TERMINATE: "terminate",
    COMMAND_TURN_START: "turn_start",
    COMMAND_TURN_INTERRUPT: "turn_interrupt",
    COMMAND_TURN_STEER: "turn_steer",
}


@dataclass(frozen=True)
class ManagedProviderContract:
    provider: str
    display_name: str
    marketing_name: str
    managed_transport: str | None
    control_plane: str | None
    # ``launch`` or ``maintenance`` (a maintenance provider keeps ingest and archive).
    support_tier: str = "launch"
    pause_tool_name: str = "structured_question"
    requires_longhouse_cli: bool = True
    launch_local: bool = True
    reattach: bool = False
    send_input: bool = False
    interrupt: bool = False
    steer_active_turn: bool = False
    answer_pause: bool = False
    terminate: bool = False
    tail_output: bool = True
    runtime_phase: bool = True
    transcript_binding: bool = True
    can_resume: bool = False
    console_adapter: str | None = None
    coordination_tools: bool = False
    turn_start: bool = False
    #: Whether this build can branch a conversation, which is a different
    #: upstream surface from resuming one. Declared per provider rather than
    #: inferred from can_resume: a release can gain or lose either alone.
    fork_thread: bool = False
    # Expected machine-control channel operation names. The engine still owns
    # the live supports[] handshake; this field documents the provider ceiling.
    machine_control_supports: tuple[str, ...] = ()
    # Evidence is separate from the support flag: an operation can be supported
    # with a lower level of proof until a live check raises it.
    operation_evidence: Mapping[str, Mapping[str, Any]] = field(default_factory=dict)
    capabilities: Mapping[str, Mapping[str, object]] = field(default_factory=dict)
    transcript_signals: Mapping[str, Mapping[str, object]] = field(default_factory=dict)

    @property
    def connection_capabilities(self) -> dict[str, int]:
        # SessionConnection.can_resume is the host reattach bit. The provider
        # contract's can_resume flag records provider-native resume support.
        #
        # send/interrupt/terminate are remote-control capabilities: the value a
        # client reads to decide whether to offer the control. They are only
        # true when the machine control channel will actually carry the command,
        # which is `machine_control_supports`, not the bare operation flag.
        # Codex declares `terminate: true` and carries no `codex.terminate`
        # support (Claude did too until it gained `claude.terminate`), so the
        # flag alone would advertise a control the dispatcher refuses before
        # the engine is ever contacted
        # (managed_control_dispatcher.py `_session_uses_engine_control`).
        # tail_output and resume have no machine-control operation; they stay on
        # the flag.
        #
        # The support must be the EXACT live-control one. Several suffixes share
        # one contract flag -- `turn_interrupt` and `interrupt` both gate on
        # `interrupt` (MACHINE_CONTROL_SUPPORT_OPERATION_BY_SUFFIX) -- so asking
        # "does any support map to this operation?" let Pi's Console-only
        # `pi.turn_interrupt` light up `can_interrupt`, i.e. a live Interrupt
        # control on a session whose `session.interrupt` the dispatcher refuses.
        return {
            "can_send_input": int(self.dispatchable_live_control("send")),
            "can_interrupt": int(self.dispatchable_live_control("interrupt")),
            "can_terminate": int(self.dispatchable_live_control("terminate")),
            "can_tail_output": int(self.tail_output),
            "can_resume": int(self.reattach),
        }

    def dispatchable_live_control(self, operation: str) -> bool:
        """Whether a live-control command for this exact operation can be
        dispatched: the contract flag is set AND the matching
        `<provider>.<operation>` machine-control support is advertised.

        `operation` is a machine-control support suffix (send/interrupt/
        terminate), not a contract flag name, precisely so a turn-scoped
        support cannot stand in for its live-control sibling."""

        return self.machine_control_capability_for_operation(operation) is not None

    def operation_evidence_for(self, operation: str) -> Mapping[str, Any]:
        return self.operation_evidence.get(operation, {})

    def supports_contract_operation(self, operation: str) -> bool:
        return bool(getattr(self, operation, False))

    def machine_control_capability_for_operation(self, operation: str) -> str | None:
        operation = str(operation or "").strip()
        contract_operation = MACHINE_CONTROL_SUPPORT_OPERATION_BY_SUFFIX.get(operation)
        if contract_operation is None or not self.supports_contract_operation(contract_operation):
            return None
        capability = f"{self.provider}.{operation}"
        return capability if capability in self.machine_control_supports else None


def managed_provider_contract_from_item(item: dict[str, object]) -> ManagedProviderContract:
    return ManagedProviderContract(
        provider=str(item["provider"]),
        display_name=str(item["display_name"]),
        marketing_name=str(item["marketing_name"]),
        managed_transport=(str(item["managed_transport"]) if item.get("managed_transport") else None),
        control_plane=(str(item["control_plane"]) if item.get("control_plane") else None),
        support_tier=str(item.get("support_tier") or "launch"),
        pause_tool_name=str(item.get("pause_tool_name") or "structured_question"),
        requires_longhouse_cli=bool(item.get("requires_longhouse_cli", True)),
        launch_local=bool(item.get("launch_local", True)),
        reattach=bool(item.get("reattach", False)),
        send_input=bool(item.get("send_input", False)),
        interrupt=bool(item.get("interrupt", False)),
        steer_active_turn=bool(item.get("steer_active_turn", False)),
        answer_pause=bool(item.get("answer_pause", False)),
        terminate=bool(item.get("terminate", False)),
        tail_output=bool(item.get("tail_output", True)),
        runtime_phase=bool(item.get("runtime_phase", True)),
        transcript_binding=bool(item.get("transcript_binding", True)),
        can_resume=bool(item.get("can_resume", False)),
        console_adapter=(str(item["console_adapter"]) if item.get("console_adapter") else None),
        coordination_tools=item.get("coordination_tools") is True,
        turn_start=bool(item.get("turn_start", False)),
        fork_thread=bool(item.get("fork_thread", False)),
        machine_control_supports=tuple(str(value) for value in item.get("machine_control_supports") or ()),
        operation_evidence={
            str(operation): {str(key): str(value) for key, value in dict(evidence).items()}
            for operation, evidence in dict(item.get("operation_evidence") or {}).items()
            if isinstance(evidence, dict)
        },
        capabilities={
            str(capability): dict(declaration)
            for capability, declaration in dict(item.get("capabilities") or {}).items()
            if isinstance(declaration, dict)
        },
        transcript_signals={
            str(signal): dict(cell) for signal, cell in dict(item.get("transcript_signals") or {}).items() if isinstance(cell, dict)
        },
    )


_CONTRACTS: tuple[ManagedProviderContract, ...] = tuple(
    managed_provider_contract_from_item(item) for item in managed_provider_contract_items()
)

_BY_PROVIDER = {contract.provider: contract for contract in _CONTRACTS}


def all_managed_provider_contracts() -> tuple[ManagedProviderContract, ...]:
    return _CONTRACTS


def transcript_signal_surfaces() -> dict[str, dict[str, str]]:
    """Stage 3 (API + UI product surface) contract per transcript signal."""

    surfaces = managed_provider_contract_manifest().get("transcript_signal_surfaces") or {}
    return {str(signal): {str(k): str(v) for k, v in dict(cell).items()} for signal, cell in surfaces.items()}


def outstanding_provider_work() -> tuple[dict[str, str], ...]:
    """Every operation Longhouse could implement and has not.

    This is the whole reason disposition exists as a field. Before it, unfinished
    work was 30 free-text hints with no schema, so "what is left?" could only be
    answered by reading the contract end to end and guessing which prose meant
    backlog and which meant a provider limitation.

    Operations blocked upstream or deliberately routed elsewhere are excluded:
    they are settled facts, not work.
    """

    from zerg.provider_contract.managed_provider_contract_manifest import _OPERATION_EVIDENCE_FIELDS

    work: list[dict[str, str]] = []
    for contract in _CONTRACTS:
        for operation in _OPERATION_EVIDENCE_FIELDS:
            evidence = contract.operation_evidence_for(operation)
            if evidence.get("disposition") != "not_implemented":
                continue
            work.append(
                {
                    "provider": contract.provider,
                    "operation": operation,
                    "support_tier": contract.support_tier,
                    "owner_action": str(evidence.get("owner_action") or ""),
                    "blocker": str(evidence.get("blocker") or "none"),
                    "reason": str(evidence.get("reason") or ""),
                }
            )
        # Transcript signals are the same kind of promise: a provider writes
        # something its terminal shows and Longhouse has not projected it yet.
        for signal, cell in sorted(contract.transcript_signals.items()):
            if cell.get("disposition") != "not_implemented":
                continue
            work.append(
                {
                    "provider": contract.provider,
                    "operation": f"transcript_signal:{signal}",
                    "support_tier": contract.support_tier,
                    "owner_action": str(cell.get("owner_action") or ""),
                    "blocker": str(cell.get("canary") or "none"),
                    "reason": str(cell.get("raw_source") or ""),
                }
            )
    for signal, cell in sorted(transcript_signal_surfaces().items()):
        if cell.get("disposition") != "not_implemented":
            continue
        work.append(
            {
                "provider": "all",
                "operation": f"transcript_signal_surface:{signal}",
                "support_tier": "launch",
                "owner_action": str(cell.get("owner_action") or ""),
                "blocker": "none",
                "reason": str(cell.get("consumer") or cell.get("notes") or ""),
            }
        )
    return tuple(work)


def contract_for_provider(provider: str | None) -> ManagedProviderContract | None:
    return _BY_PROVIDER.get(str(provider or "").strip().lower())


def machine_control_capability_for_command(provider: str | None, command_type: str | None) -> str | None:
    contract = contract_for_provider(provider)
    operation = _MACHINE_CONTROL_SUFFIX_BY_COMMAND.get(str(command_type or "").strip())
    if contract is None or operation is None:
        return None
    return contract.machine_control_capability_for_operation(operation)
