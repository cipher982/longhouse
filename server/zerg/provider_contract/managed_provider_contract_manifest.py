from __future__ import annotations

import hashlib
import json
import os
import re
from copy import deepcopy
from functools import lru_cache
from pathlib import Path
from typing import Any

_REQUIRED_STRING_FIELDS = (
    "provider",
    "display_name",
    "marketing_name",
    "provider_cli_binary",
)
_NULLABLE_STRING_FIELDS = ("managed_transport", "control_plane")
_REQUIRED_BOOL_FIELDS = (
    "requires_longhouse_cli",
    "launch_local",
    "reattach",
    "send_input",
    "interrupt",
    "steer_active_turn",
    "answer_pause",
    "terminate",
    "tail_output",
    "runtime_phase",
    "transcript_binding",
    "startup_coordination_context",
    "can_resume",
    "turn_start",
    # Forking a thread is not implied by resuming one: a build can continue a
    # conversation without being able to branch it. Branch availability reads
    # this rather than inferring capability from can_resume.
    "fork_thread",
    "live_proof",
)
_STRING_LIST_FIELDS = (
    "control_plane_aliases",
    "machine_control_supports",
    "adapter_sources",
    "wire_families",
    "observation_sources",
    "harness_safe_managed_session_scenarios",
)
_FACTORY_STRING_FIELDS = ("normalization_ruleset", "presentation_ruleset")
# The provider sets of the release-proof and QA lanes (factory_provider_names) are
# derived from this field rather than from hand-maintained tuples in each lane. ``launch`` providers run every lane;
# ``maintenance`` providers keep ingest, archive, and transcript scenarios but
# are excluded from control-proof lanes.
_SUPPORT_TIERS = frozenset({"launch", "maintenance"})
_PROOF_PROFILE_NAMES = frozenset({"pull_request", "release_candidate", "continuous"})
_PROOF_PROFILE_VALUES = frozenset({"hermetic", "staged_release", "privacy_safe_live_replay"})
_RELEASE_CHANNELS = frozenset({"github_releases", "npm_registry", "observed_only"})
_RELEASE_VERSION_DISCOVERY = frozenset({"stable_github_releases", "npm_latest_dist_tag", "observed_install"})
_RELEASE_VERIFICATION = frozenset({"sha256_asset_digest_and_version", "npm_sha512_integrity_and_version", "closure_digest_and_version"})
_RELEASE_CHANNEL_POLICY = {
    "github_releases": ("stable_github_releases", "sha256_asset_digest_and_version"),
    "npm_registry": ("npm_latest_dist_tag", "npm_sha512_integrity_and_version"),
    "observed_only": ("observed_install", "closure_digest_and_version"),
}
_PLATFORM_ARTIFACT_KEYS = frozenset(
    {
        "linux-x86_64",
        "linux-aarch64",
        "darwin-x86_64",
        "darwin-aarch64",
        "windows-x86_64",
        "windows-aarch64",
    }
)
_HARNESS_SAFE_MANAGED_SESSION_SCENARIOS = frozenset({"launch_managed_session", "send_receive"})
_OPERATION_EVIDENCE_FIELDS = (
    "launch_local",
    "reattach",
    "send_input",
    "interrupt",
    "steer_active_turn",
    "answer_pause",
    "terminate",
    "tail_output",
    "runtime_phase",
    "transcript_binding",
    "turn_start",
    "fork_thread",
)
# Every managed operation a contract declares, with evidence; provider_support_state
# reports one row per entry.
CONTRACT_OPERATIONS = _OPERATION_EVIDENCE_FIELDS
MACHINE_CONTROL_SUPPORT_OPERATION_BY_SUFFIX = {
    "send": "send_input",
    "interrupt": "interrupt",
    "steer": "steer_active_turn",
    "answer_pause": "answer_pause",
    "terminate": "terminate",
    "turn_start": "turn_start",
    "turn_interrupt": "interrupt",
    # A Console steer enters a running Console turn, so it rides on Console
    # turn support rather than the Helm-only steer_active_turn flag.
    "turn_steer": "turn_start",
    # Closing parked work is a Console capability, admitted only where
    # turn_start is supported.
    "invocation_close": "turn_start",
}
_OPERATION_EVIDENCE_LEVELS = frozenset(
    {
        "none",
        "source_review",
        "hermetic",
        "live_no_token",
        "scripted_model",
        "live_token",
    }
)
# Public for the engine manifest generator, which renders it for the engine.
OPERATION_EVIDENCE_LEVELS = _OPERATION_EVIDENCE_LEVELS
_CAPABILITY_DISPOSITIONS = frozenset({"implemented", "not_implemented", "upstream_absent", "policy_disabled"})
# Operation evidence answers three independent questions, and collapsing them is
# what made "what is left?" unanswerable. ``disposition`` is implementation truth
# and deliberately shares the capability vocabulary above, so there is one
# implementation vocabulary rather than two. ``level`` stays the evidence axis.
# ``blocker`` records why a promotion has not happened, which is a property of the
# schedule rather than of the operation.
_OPERATION_DISPOSITIONS = _CAPABILITY_DISPOSITIONS
_OPERATION_BLOCKERS = frozenset({"none", "budget", "upstream", "policy"})
_OPERATION_EVIDENCE_KEYS = frozenset(
    {
        "level",
        "source",
        "next",
        "disposition",
        "reason",
        "routed_to",
        "owner_action",
        "blocker",
        "observed_provider_version",
        "required_assertions",
    }
)
_CAPABILITY_ACTION_GATES = frozenset({"ceiling", "warn", "strict"})
_CAPABILITY_EVIDENCE_CLASSES = frozenset({"hermetic", "live_no_token", "scripted_model", "live_token"})
_CAPABILITY_REASON_CODES = frozenset(
    {"semantic_proof_missing", "upstream_unavailable", "upstream_unknown", "longhouse_unimplemented", "policy_disabled"}
)
_INTERACTION_PROBE_DISPOSITIONS = frozenset({"implemented", "not_implemented", "upstream_absent", "policy_disabled"})
_INTERACTION_PROBE_EVIDENCE_CLASSES = frozenset({"hermetic", "live_no_token", "scripted_model", "live_token"})
_INTERACTION_PROBE_KINDS = frozenset(
    {
        "durable_user_message",
        "local_control",
        "local_control_output",
        "provider_system",
        "provider_notification",
        "conversation_boundary",
        "unknown_user_input",
    }
)
_INTERACTION_PROBE_SURFACES = frozenset({"helm_tui", "console", "shadow", "provider_file", "hook"})


def _is_sha256_digest(value: object) -> bool:
    return isinstance(value, str) and len(value) == 64 and all(character in "0123456789abcdef" for character in value)


def _validate_string_field(item: dict[str, Any], field: str) -> None:
    if not isinstance(item.get(field), str) or not str(item.get(field)).strip():
        provider = item.get("provider") or "<unknown>"
        raise ValueError(f"managed provider contract {provider}: {field} must be a non-empty string")


def _validate_bool_field(item: dict[str, Any], field: str) -> None:
    if not isinstance(item.get(field), bool):
        provider = item.get("provider") or "<unknown>"
        raise ValueError(f"managed provider contract {provider}: {field} must be a boolean")


def _validate_string_list_field(item: dict[str, Any], field: str) -> None:
    value = item.get(field)
    if not isinstance(value, list) or not all(isinstance(entry, str) and entry.strip() for entry in value):
        provider = item.get("provider") or "<unknown>"
        raise ValueError(f"managed provider contract {provider}: {field} must be a list of non-empty strings")


def _validate_operation_evidence(item: dict[str, Any]) -> None:
    provider = item.get("provider") or "<unknown>"
    evidence = item.get("operation_evidence")
    if not isinstance(evidence, dict):
        raise ValueError(f"managed provider contract {provider}: operation_evidence must be an object")
    missing = [field for field in _OPERATION_EVIDENCE_FIELDS if field not in evidence]
    if missing:
        joined = ", ".join(missing)
        raise ValueError(f"managed provider contract {provider}: operation_evidence missing {joined}")
    extra = [field for field in evidence if field not in _OPERATION_EVIDENCE_FIELDS]
    if extra:
        joined = ", ".join(str(field) for field in extra)
        raise ValueError(f"managed provider contract {provider}: operation_evidence has unknown keys {joined}")
    for field in _OPERATION_EVIDENCE_FIELDS:
        entry = evidence.get(field)
        if not isinstance(entry, dict):
            raise ValueError(f"managed provider contract {provider}: operation_evidence.{field} must be an object")
        proof = entry.get("required_assertions")
        if proof is not None:
            _validate_required_assertions(f"managed provider contract {provider}: operation_evidence.{field}", proof)
            if entry.get("disposition") != "implemented":
                raise ValueError(
                    f"managed provider contract {provider}: operation_evidence.{field}.required_assertions "
                    "only prove an implemented operation"
                )
            for key, derived in proof_backed_operation_evidence(proof).items():
                if key in entry and entry[key] != derived:
                    raise ValueError(
                        f"managed provider contract {provider}: operation_evidence.{field}.{key} is derived from "
                        "required_assertions; remove the hand-written value"
                    )
        level = entry.get("level") if proof is None else proof_backed_operation_evidence(proof)["level"]
        source = entry.get("source") if proof is None else proof_backed_operation_evidence(proof)["source"]
        if level not in _OPERATION_EVIDENCE_LEVELS:
            raise ValueError(
                f"managed provider contract {provider}: operation_evidence.{field}.level must be one of "
                f"{sorted(_OPERATION_EVIDENCE_LEVELS)}"
            )
        if not isinstance(source, str) or not source.strip():
            raise ValueError(f"managed provider contract {provider}: operation_evidence.{field}.source must be a non-empty string")
        if item.get(field) is True and level == "none":
            raise ValueError(f"managed provider contract {provider}: supported operation {field} cannot have evidence level none")
        if item.get(field) is False and level != "none":
            raise ValueError(f"managed provider contract {provider}: unsupported operation {field} must have evidence level none")
        if "next" in entry and (not isinstance(entry["next"], str) or not entry["next"].strip()):
            raise ValueError(f"managed provider contract {provider}: operation_evidence.{field}.next must be a non-empty string")
        unknown_keys = sorted(key for key in entry if key not in _OPERATION_EVIDENCE_KEYS)
        if unknown_keys:
            raise ValueError(f"managed provider contract {provider}: operation_evidence.{field} has unknown keys {', '.join(unknown_keys)}")
    # Dispositions validate in a second pass so a concrete per-field problem is
    # reported before the blanket classification requirement.
    for field in _OPERATION_EVIDENCE_FIELDS:
        _validate_operation_disposition(
            provider=str(provider),
            operation=field,
            entry=evidence[field],
            supported=item.get(field) is True,
        )


def proof_backed_operation_evidence(assertions: list[dict[str, Any]]) -> dict[str, str]:
    """The evidence level and source an assertion-backed operation reports.

    Both are derived rather than written: an operation's proof is the factory
    assertions that execute it, so a hand-written level or source can only
    drift from them. The level is the weakest evidence any required assertion
    accepts, because a chip is only as proven as its weakest edge.
    """

    # Summary ordering only; proof projections and chip edges remain class-specific.
    ranks = ("hermetic", "live_no_token", "scripted_model", "live_token")
    level = min(
        (max(assertion["acceptable_evidence"], key=ranks.index) for assertion in assertions),
        key=ranks.index,
    )
    cells = ", ".join(
        f"{assertion['id']}/{assertion['variant']}" if assertion.get("variant") else str(assertion["id"]) for assertion in assertions
    )
    return {"level": level, "source": f"factory assertions: {cells}"}


def _require_operation_string(*, provider: str, operation: str, entry: dict[str, Any], key: str, because: str) -> None:
    value = entry.get(key)
    if not isinstance(value, str) or not value.strip():
        raise ValueError(f"managed provider contract {provider}: operation_evidence.{operation}.{key} is required {because}")


def _validate_operation_disposition(*, provider: str, operation: str, entry: dict[str, Any], supported: bool) -> None:
    """Enforce the disposition invariants for one operation.

    Every cell must be classified, and once classified it must be internally
    consistent: the whole point is that an agent can trust a cell without
    reading the implementation behind it.
    """

    disposition = entry.get("disposition")
    if disposition not in _OPERATION_DISPOSITIONS:
        raise ValueError(
            f"managed provider contract {provider}: operation_evidence.{operation}.disposition must be one of "
            f"{sorted(_OPERATION_DISPOSITIONS)}"
        )
    blocker = entry.get("blocker", "none")
    if blocker not in _OPERATION_BLOCKERS:
        raise ValueError(
            f"managed provider contract {provider}: operation_evidence.{operation}.blocker must be one of {sorted(_OPERATION_BLOCKERS)}"
        )
    # The support flag and the disposition are two statements about the same
    # fact, so they may not disagree.
    if supported != (disposition == "implemented"):
        raise ValueError(
            f"managed provider contract {provider}: operation_evidence.{operation}.disposition "
            f"{disposition!r} contradicts the {operation} support flag"
        )
    if disposition in {"upstream_absent", "policy_disabled"}:
        _require_operation_string(
            provider=provider,
            operation=operation,
            entry=entry,
            key="reason",
            because=f"when disposition is {disposition}",
        )
    if disposition == "policy_disabled":
        # Without this a client author cannot find the path that does work.
        _require_operation_string(
            provider=provider,
            operation=operation,
            entry=entry,
            key="routed_to",
            because="when disposition is policy_disabled",
        )
    if disposition == "upstream_absent":
        # A stale absence is re-checked when release identity changes; that is how
        # the factory learns an upstream gap closed.
        _require_operation_string(
            provider=provider,
            operation=operation,
            entry=entry,
            key="observed_provider_version",
            because="when disposition is upstream_absent",
        )
    if disposition == "not_implemented":
        _require_operation_string(
            provider=provider,
            operation=operation,
            entry=entry,
            key="owner_action",
            because="so unfinished Longhouse work names the canary that would close it",
        )


_AUTH_PROBE_DISPOSITIONS = _CAPABILITY_DISPOSITIONS
_AUTH_PROBE_FORMATS = frozenset({"exit_code", "json"})


def _validate_auth_probe(item: dict[str, Any]) -> None:
    """Enforce that a declared readiness probe is runnable and honest.

    Readiness exists so a machine can say why a provider is unusable instead of
    reporting a bare `adapter_unavailable`. That is only worth trusting if a
    declared probe is real: `implemented` must carry the argv and the reading
    rule, and every other disposition must say why it is absent rather than
    leaving a provider silently unprobed.
    """

    provider = str(item.get("provider") or "<unknown>")
    probe = item.get("auth_probe")
    if probe is None:
        return
    if not isinstance(probe, dict):
        raise ValueError(f"managed provider contract {provider}: auth_probe must be an object")
    disposition = probe.get("disposition")
    if disposition not in _AUTH_PROBE_DISPOSITIONS:
        raise ValueError(f"managed provider contract {provider}: auth_probe.disposition must be one of {sorted(_AUTH_PROBE_DISPOSITIONS)}")
    if disposition != "implemented":
        # A gap has to name itself. `not_implemented` is backlog and owes the
        # observation that would close it; the other two are decisions and owe
        # the reason they are decisions.
        required = "owner_action" if disposition == "not_implemented" else "reason"
        if not str(probe.get(required) or "").strip():
            raise ValueError(f"managed provider contract {provider}: auth_probe.{required} is required for disposition {disposition}")
        for unexpected in ("argv", "format"):
            if unexpected in probe:
                raise ValueError(
                    f"managed provider contract {provider}: auth_probe.{unexpected} is meaningless for disposition {disposition}"
                )
        return
    argv = probe.get("argv")
    if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) and arg for arg in argv):
        raise ValueError(f"managed provider contract {provider}: auth_probe.argv must be a non-empty list of strings")
    probe_format = probe.get("format")
    if probe_format not in _AUTH_PROBE_FORMATS:
        raise ValueError(f"managed provider contract {provider}: auth_probe.format must be one of {sorted(_AUTH_PROBE_FORMATS)}")
    if probe_format == "json":
        if not str(probe.get("logged_in_field") or "").strip():
            raise ValueError(f"managed provider contract {provider}: auth_probe.logged_in_field is required for format json")
    else:
        for unexpected in ("logged_in_field", "plan_field", "credential_override_field"):
            if unexpected in probe:
                raise ValueError(f"managed provider contract {provider}: auth_probe.{unexpected} requires format json")


_SIGN_IN_FLOWS = frozenset({"device_code", "paste_code"})


def _validate_sign_in(item: dict[str, Any]) -> None:
    """A declared sign-in relay must name exactly what the engine will run.

    The Machine Agent runs only this argv against the provider CLI and relays
    the URL/code it prints; nothing else is ever executed for sign-in.
    """

    provider = str(item.get("provider") or "<unknown>")
    block = item.get("sign_in")
    if block is None:
        return
    if not isinstance(block, dict):
        raise ValueError(f"managed provider contract {provider}: sign_in must be an object")
    disposition = block.get("disposition")
    if disposition not in _AUTH_PROBE_DISPOSITIONS:
        raise ValueError(f"managed provider contract {provider}: sign_in.disposition must be one of {sorted(_AUTH_PROBE_DISPOSITIONS)}")
    if disposition != "implemented":
        required = "owner_action" if disposition == "not_implemented" else "reason"
        if not str(block.get(required) or "").strip():
            raise ValueError(f"managed provider contract {provider}: sign_in.{required} is required for disposition {disposition}")
        return
    argv = block.get("argv")
    if not isinstance(argv, list) or not argv or not all(isinstance(arg, str) and arg for arg in argv):
        raise ValueError(f"managed provider contract {provider}: sign_in.argv must be a non-empty list of strings")
    if block.get("flow") not in _SIGN_IN_FLOWS:
        raise ValueError(f"managed provider contract {provider}: sign_in.flow must be one of {sorted(_SIGN_IN_FLOWS)}")
    unknown = set(block) - {"disposition", "argv", "flow", "prerequisite"}
    if unknown:
        raise ValueError(f"managed provider contract {provider}: sign_in has unknown keys {', '.join(sorted(unknown))}")


def _validate_machine_control_supports(item: dict[str, Any]) -> None:
    provider = str(item.get("provider") or "<unknown>")
    for support in item.get("machine_control_supports") or ():
        prefix, separator, suffix = str(support).partition(".")
        if separator != "." or not prefix or not suffix:
            raise ValueError(f"managed provider contract {provider}: machine_control_supports entry {support!r} must be provider.operation")
        if prefix != provider:
            raise ValueError(
                f"managed provider contract {provider}: machine_control_supports entry {support!r} must use provider prefix {provider}"
            )
        if suffix == "invocation_close" and provider not in {"claude", "codex", "omp"}:
            raise ValueError(f"managed provider contract {provider}: invocation_close is only supported for claude, codex, and omp")
        operation = MACHINE_CONTROL_SUPPORT_OPERATION_BY_SUFFIX.get(suffix)
        if operation is None:
            raise ValueError(
                f"managed provider contract {provider}: machine_control_supports entry {support!r} has unknown operation {suffix!r}"
            )
        if item.get(operation) is not True:
            raise ValueError(f"managed provider contract {provider}: machine_control_supports entry {support!r} requires {operation}=true")


def _validate_capabilities(item: dict[str, Any]) -> None:
    provider = str(item.get("provider") or "<unknown>")
    capabilities = item.get("capabilities", {})
    if not isinstance(capabilities, dict):
        raise ValueError(f"managed provider contract {provider}: capabilities must be an object")
    for capability_id, declaration in capabilities.items():
        prefix = f"managed provider contract {provider}: capabilities.{capability_id}"
        if not isinstance(capability_id, str) or "." not in capability_id:
            raise ValueError(f"{prefix} must use a dotted semantic ID")
        if not isinstance(declaration, dict):
            raise ValueError(f"{prefix} must be an object")
        if declaration.get("disposition") not in _CAPABILITY_DISPOSITIONS:
            raise ValueError(f"{prefix}.disposition must be one of {sorted(_CAPABILITY_DISPOSITIONS)}")
        if declaration.get("action_gate") not in _CAPABILITY_ACTION_GATES:
            raise ValueError(f"{prefix}.action_gate must be one of {sorted(_CAPABILITY_ACTION_GATES)}")
        _validate_capability_string(prefix, declaration, "reason_code")
        if declaration["reason_code"] not in _CAPABILITY_REASON_CODES:
            raise ValueError(f"{prefix}.reason_code is unknown")
        _validate_capability_string(prefix, declaration, "policy_key")
        contexts = declaration.get("contexts", {})
        if not isinstance(contexts, dict):
            raise ValueError(f"{prefix}.contexts must be an object")
        modes = contexts.get("modes", [])
        if not isinstance(modes, list) or not all(isinstance(mode, str) and mode for mode in modes):
            raise ValueError(f"{prefix}.contexts.modes must be a string list")
        runtime_prerequisites = declaration.get("runtime_prerequisites")
        if not isinstance(runtime_prerequisites, list) or not all(
            isinstance(prerequisite, str) and prerequisite for prerequisite in runtime_prerequisites
        ):
            raise ValueError(f"{prefix}.runtime_prerequisites must be a string list")
        _validate_required_assertions(prefix, declaration.get("required_assertions"))


def _validate_required_assertions(prefix: str, assertions: Any) -> None:
    if not isinstance(assertions, list) or not assertions:
        raise ValueError(f"{prefix}.required_assertions must be a non-empty list")
    for assertion in assertions:
        if not isinstance(assertion, dict):
            raise ValueError(f"{prefix}.required_assertions entries must be objects")
        for field in ("id", "scenario_id"):
            _validate_capability_string(f"{prefix}.required_assertions", assertion, field)
        variant = assertion.get("variant")
        if variant is not None and (not isinstance(variant, str) or not variant.strip()):
            raise ValueError(f"{prefix}.required_assertions variant must be a non-empty string when present")
        _validate_capability_string(f"{prefix}.required_assertions", assertion, "oracle_source")
        revision = assertion.get("minimum_scenario_revision")
        if not isinstance(revision, int) or isinstance(revision, bool) or revision < 1:
            raise ValueError(f"{prefix}.required_assertions minimum_scenario_revision must be positive")
        evidence = assertion.get("acceptable_evidence")
        if not isinstance(evidence, list) or not evidence or not set(evidence) <= _CAPABILITY_EVIDENCE_CLASSES:
            raise ValueError(f"{prefix}.required_assertions acceptable_evidence is invalid")
        required_classes = assertion.get("required_evidence_classes")
        if required_classes is not None:
            if (
                not isinstance(required_classes, list)
                or not required_classes
                or any(not isinstance(item, str) or item not in evidence for item in required_classes)
                or len(set(required_classes)) != len(required_classes)
            ):
                raise ValueError(f"{prefix}.required_assertions required_evidence_classes is invalid")
            class_ages = assertion.get("max_age_seconds_by_evidence_class")
            if not isinstance(class_ages, dict) or set(class_ages) != set(required_classes):
                raise ValueError(f"{prefix}.required_assertions max_age_seconds_by_evidence_class must cover every required class")
            if any(not isinstance(age, int) or isinstance(age, bool) or age < 1 for age in class_ages.values()):
                raise ValueError(f"{prefix}.required_assertions per-class max ages must be positive integers")
        elif "max_age_seconds_by_evidence_class" in assertion:
            raise ValueError(f"{prefix}.required_assertions per-class max ages require required_evidence_classes")
        max_age = assertion.get("max_age_seconds")
        if not isinstance(max_age, int) or isinstance(max_age, bool) or max_age < 1:
            raise ValueError(f"{prefix}.required_assertions max_age_seconds must be positive")
        priority = assertion.get("assurance_priority", "release_gate")
        if priority not in {"release_gate", "sampled", "ordinary_ci"}:
            raise ValueError(f"{prefix}.required_assertions assurance_priority must be release_gate, sampled, or ordinary_ci")


TRANSCRIPT_SIGNAL_IDS = frozenset(
    {
        "turn.duration",
        "session.recap",
        "session.title",
        "step.usage",
        "step.api_error",
        "context.compaction",
        "input.queue",
        "step.thinking",
        # Turn structure: how one turn's records relate to each other. Every
        # frontier model interleaves reasoning, text and tool calls until the
        # turn ends; providers differ in whether they mark in-turn commentary
        # apart from the final answer (`message.phase`), whether the harness
        # records why a turn ended (`turn.end`, distinct from the model's own
        # stop signal), and whether a tool call carries the agent's stated
        # purpose (`tool.intent`).
        "message.phase",
        "turn.end",
        "tool.intent",
        # Delegation: work a session hands to another worker, or that runs
        # beside it. Same axis as the turn signals — these are things the
        # provider writes that the render surface never shows, and they carry
        # the same obligation: every provider declares every id, so absence is
        # a decision rather than an omission.
        "delegation.spawn",
        "delegation.background",
        "delegation.workflow",
        "delegation.scheduled",
        "delegation.peer_message",
        # Agent-maintained work checklist / plan steps (`update_steps`,
        # `TodoWrite`, `TaskCreate`/`TaskUpdate`, `update_plan`, `todowrite`,
        # OMP `todo`).
        "session.checklist",
        # The goal a provider works toward across turns (OMP `/goal` mode).
        "session.goal",
    }
)
_TRANSCRIPT_SIGNAL_TRIGGERS = frozenset(
    {
        "turn_end",
        "first_turn",
        "idle_after_turn",
        "send_while_working",
        "slash_compact",
        "none_reliable",
        "census",
        "spawn_subagent",
        "background_work",
        "workflow_run",
        "cron_create",
        "peer_send",
        "plan_update",
    }
)
_TRANSCRIPT_SIGNAL_KEYS = frozenset(
    {"disposition", "raw_source", "entrypoints", "first_seen_version", "fixture", "canary", "trigger", "owner_action", "fields"}
)
STEP_USAGE_FIELD_NAMES = (
    "context_tokens",
    "context_window",
    "output_tokens",
    "thinking_tokens",
    "cache_tokens",
    "cost_usd",
    "effort",
)
_STEP_USAGE_FIELD_STATES = frozenset({"native", "derived", "absent"})
_SURFACE_DISPOSITIONS = frozenset({"implemented", "not_implemented", "internal_only"})
_SURFACE_KEYS = frozenset({"disposition", "consumer", "owner_action", "surface_proof", "notes"})


def _validate_step_usage_fields(prefix: str, disposition: str, fields: Any) -> None:
    if fields is None:
        return
    if not isinstance(fields, dict):
        raise ValueError(f"{prefix}.fields must be an object")
    expected = set(STEP_USAGE_FIELD_NAMES)
    missing = expected - set(fields)
    unknown = set(fields) - expected
    if missing:
        raise ValueError(f"{prefix}.fields missing {', '.join(sorted(missing))}")
    if unknown:
        raise ValueError(f"{prefix}.fields has unknown keys {', '.join(sorted(unknown))}")
    for field_name, state in fields.items():
        if state not in _STEP_USAGE_FIELD_STATES:
            raise ValueError(f"{prefix}.fields.{field_name} must be one of {sorted(_STEP_USAGE_FIELD_STATES)}")
    if disposition != "implemented" and any(state != "absent" for state in fields.values()):
        raise ValueError(f"{prefix}.fields cannot claim native or derived while step.usage is {disposition}")


def _validate_transcript_signal_surfaces(payload: dict[str, Any], items: list[dict[str, Any]]) -> dict[str, dict[str, Any]] | None:
    surfaces = payload.get("transcript_signal_surfaces")
    if surfaces is None:
        return None
    if not isinstance(surfaces, dict):
        raise ValueError("managed provider contract manifest: transcript_signal_surfaces must be an object")
    missing = TRANSCRIPT_SIGNAL_IDS - set(surfaces)
    if missing:
        raise ValueError(f"managed provider contract manifest: transcript_signal_surfaces missing {', '.join(sorted(missing))}")
    launch_implemented = {
        signal_id
        for item in items
        if item.get("support_tier") == "launch"
        for signal_id, cell in (item.get("transcript_signals") or {}).items()
        if isinstance(cell, dict) and cell.get("disposition") == "implemented"
    }
    for signal_id, entry in surfaces.items():
        prefix = f"managed provider contract manifest: transcript_signal_surfaces.{signal_id}"
        if signal_id not in TRANSCRIPT_SIGNAL_IDS:
            raise ValueError(f"{prefix} is not a shared signal id")
        if not isinstance(entry, dict):
            raise ValueError(f"{prefix} must be an object")
        unknown = set(entry) - _SURFACE_KEYS
        if unknown:
            raise ValueError(f"{prefix} has unknown keys {', '.join(sorted(unknown))}")
        disposition = entry.get("disposition")
        if disposition not in _SURFACE_DISPOSITIONS:
            raise ValueError(f"{prefix}.disposition must be one of {sorted(_SURFACE_DISPOSITIONS)}")
        if disposition == "implemented":
            proof = entry.get("surface_proof")
            if not isinstance(proof, str) or not proof.strip():
                raise ValueError(f"{prefix} is implemented but names no surface_proof")
            if signal_id not in launch_implemented:
                raise ValueError(f"{prefix} cannot be implemented without at least one launch-tier provider implementing ingest")
        elif disposition == "not_implemented":
            if not (isinstance(entry.get("owner_action"), str) and entry["owner_action"].strip()):
                raise ValueError(f"{prefix} is not_implemented but names no owner_action")
        elif disposition == "internal_only":
            if not (isinstance(entry.get("consumer"), str) and entry["consumer"].strip()):
                raise ValueError(f"{prefix} is internal_only but names no consumer")
        notes = entry.get("notes")
        if notes is not None and (not isinstance(notes, str) or not notes.strip()):
            raise ValueError(f"{prefix}.notes must be a non-empty string when present")
    return deepcopy(surfaces)


# Signals carried as canonical item facts on render rows
# (engine/src/pipeline/items.rs), and what a row must hold to prove each.
_ITEM_SIGNAL_PROOF: dict[str, Any] = {
    "message.phase": lambda item: "phase" in item and "phase_source" in item,
    "step.thinking": lambda item: item.get("kind") == "reasoning" and "visibility" in item,
    "turn.end": lambda item: item.get("kind") == "turn_end" and "end_reason" in item,
    "tool.intent": lambda item: bool(item.get("intent")),
}


def _validate_signal_golden_fixtures(
    items: list[dict[str, Any]],
    surfaces: dict[str, dict[str, Any]] | None,
    *,
    source_root: Path,
) -> None:
    for item in items:
        provider = str(item["provider"])
        for signal_id, cell in (item.get("transcript_signals") or {}).items():
            fixture = cell.get("fixture")
            if not fixture:
                continue
            relative = Path(str(fixture))
            if relative.is_absolute() or ".." in relative.parts:
                raise ValueError(f"managed provider contract {provider}: unsafe fixture path {fixture!r}")
            fixture_path = source_root / relative
            if not fixture_path.is_file():
                raise ValueError(f"managed provider contract {provider}: fixture not found: {fixture}")
            prove_item = _ITEM_SIGNAL_PROOF.get(signal_id)
            if prove_item is not None:
                # Item signals ride on rows, not provider facts: the fixture's
                # committed event snapshot must hold a row proving it.
                expected_events = fixture_path.with_suffix(".expected.json")
                if not expected_events.is_file():
                    raise ValueError(
                        f"managed provider contract {provider}: {signal_id} fixture {fixture} has no event snapshot "
                        f"{expected_events.relative_to(source_root)}"
                    )
                events = json.loads(expected_events.read_text(encoding="utf-8")).get("events", [])
                if not any(prove_item(event.get("item") or {}) for event in events):
                    raise ValueError(
                        f"managed provider contract {provider}: {expected_events.relative_to(source_root)} has no row proving {signal_id}"
                    )
                continue
            if relative.suffix == ".jsonl":
                expected_facts = fixture_path.with_suffix(".facts.expected.json")
                if expected_facts.is_file():
                    data = json.loads(expected_facts.read_text(encoding="utf-8"))
                    matching = [f for f in data.get("facts", []) if f.get("kind") == signal_id]
                    if not matching:
                        raise ValueError(
                            f"managed provider contract {provider}: {expected_facts.relative_to(source_root)} has no {signal_id} fact"
                        )
                    if signal_id == "step.usage" and isinstance(cell.get("fields"), dict):
                        payload_keys = {k for fact in matching for k in (fact.get("payload") or {})}
                        for field_name, state in cell["fields"].items():
                            if state != "native":
                                continue
                            if field_name == "cache_tokens":
                                has_field = "cache_read_input_tokens" in payload_keys or "cache_creation_input_tokens" in payload_keys
                            else:
                                has_field = field_name in payload_keys
                            if not has_field:
                                raise ValueError(
                                    f"managed provider contract {provider}: step.usage.fields.{field_name}=native missing from {expected_facts.relative_to(source_root)}"
                                )
    if surfaces:
        for signal_id, entry in surfaces.items():
            proof = entry.get("surface_proof")
            if not isinstance(proof, str) or not proof.strip() or proof.startswith("assurance:"):
                continue
            relative = Path(proof)
            if relative.is_absolute() or ".." in relative.parts:
                raise ValueError(f"managed provider contract manifest: unsafe surface_proof path {proof!r}")
            if not (source_root / relative).is_file():
                raise ValueError(f"managed provider contract manifest: surface_proof not found for {signal_id}: {proof}")


def _validate_transcript_signals(item: dict[str, Any]) -> None:
    """The transcript-signal axis: one cell per shared signal id, per provider.

    A cell says what the provider writes (raw_source), how proven our side is
    (fixture) and theirs (canary + trigger), and what is left (owner_action on
    not_implemented). Every provider must declare every signal so absence is
    a decision, never an omission.
    """
    provider = str(item.get("provider") or "<unknown>")
    signals = item.get("transcript_signals")
    if not isinstance(signals, dict):
        raise ValueError(f"managed provider contract {provider}: transcript_signals must be an object")
    missing = TRANSCRIPT_SIGNAL_IDS - set(signals)
    if missing:
        raise ValueError(f"managed provider contract {provider}: transcript_signals missing {', '.join(sorted(missing))}")
    for signal_id, cell in signals.items():
        prefix = f"managed provider contract {provider}: transcript_signals.{signal_id}"
        if signal_id not in TRANSCRIPT_SIGNAL_IDS:
            raise ValueError(f"{prefix} is not a shared signal id")
        if not isinstance(cell, dict):
            raise ValueError(f"{prefix} must be an object")
        unknown = set(cell) - _TRANSCRIPT_SIGNAL_KEYS
        if unknown:
            raise ValueError(f"{prefix} has unknown keys {', '.join(sorted(unknown))}")
        disposition = cell.get("disposition")
        if disposition not in _CAPABILITY_DISPOSITIONS:
            raise ValueError(f"{prefix}.disposition must be one of {sorted(_CAPABILITY_DISPOSITIONS)}")
        _validate_capability_string(prefix, cell, "raw_source")
        _validate_capability_string(prefix, cell, "canary")
        if cell.get("trigger") not in _TRANSCRIPT_SIGNAL_TRIGGERS:
            raise ValueError(f"{prefix}.trigger must be one of {sorted(_TRANSCRIPT_SIGNAL_TRIGGERS)}")
        entrypoints = cell.get("entrypoints", [])
        if not isinstance(entrypoints, list) or not all(isinstance(value, str) and value for value in entrypoints):
            raise ValueError(f"{prefix}.entrypoints must be a string list")
        if disposition == "implemented" and not (isinstance(cell.get("fixture"), str) and cell["fixture"].strip()):
            raise ValueError(f"{prefix} is implemented but names no fixture")
        if disposition == "not_implemented" and not (isinstance(cell.get("owner_action"), str) and cell["owner_action"].strip()):
            raise ValueError(f"{prefix} is not_implemented but names no owner_action")
        version = cell.get("first_seen_version")
        if version is not None and (not isinstance(version, str) or not version.strip()):
            raise ValueError(f"{prefix}.first_seen_version must be a non-empty string when present")
        if "fields" in cell:
            if signal_id != "step.usage":
                raise ValueError(f"{prefix}.fields is only supported on step.usage")
            _validate_step_usage_fields(prefix, str(disposition), cell["fields"])


_LIVE_STREAM_MODES = ("console", "helm")
_LIVE_STREAM_STATES = frozenset({"expected", "known_bad", "not_measurable"})


def _validate_live_stream_signals(item: dict[str, Any]) -> None:
    """Whether live reply text is expected per mode, its source, and why a cell is known bad or unmeasurable.

    The terminal-truth harness reads its expectations from here.
    """
    provider = str(item.get("provider") or "<unknown>")
    signals = item.get("live_stream_signals")
    if not isinstance(signals, dict) or set(signals) != set(_LIVE_STREAM_MODES):
        raise ValueError(f"managed provider contract {provider}: live_stream_signals must have exactly {list(_LIVE_STREAM_MODES)}")
    for mode, cell in signals.items():
        prefix = f"managed provider contract {provider}: live_stream_signals.{mode}"
        if not isinstance(cell, dict):
            raise ValueError(f"{prefix} must be an object")
        unknown = set(cell) - {"live_reply_text", "source", "reason"}
        if unknown:
            raise ValueError(f"{prefix} has unknown keys {', '.join(sorted(unknown))}")
        state = cell.get("live_reply_text")
        if state not in _LIVE_STREAM_STATES:
            raise ValueError(f"{prefix}.live_reply_text must be one of {sorted(_LIVE_STREAM_STATES)}")
        _validate_capability_string(prefix, cell, "source")
        if state != "expected" and not (isinstance(cell.get("reason"), str) and cell["reason"].strip()):
            raise ValueError(f"{prefix} is {state} but names no reason")


def _validate_factory_contract(item: dict[str, Any]) -> None:
    provider = str(item.get("provider") or "<unknown>")
    for field in _FACTORY_STRING_FIELDS:
        _validate_string_field(item, field)
    if not isinstance(item.get("permission_prompt_surface"), bool):
        raise ValueError(f"managed provider contract {provider}: permission_prompt_surface must be a boolean")
    channel = item.get("external_event_channel")
    if channel is not None and (not isinstance(channel, str) or not channel.strip()):
        raise ValueError(f"managed provider contract {provider}: external_event_channel must be a non-empty string or null")
    _validate_string_field(item, "pause_tool_name")
    for field in ("harness_safe_no_token_prompt", "harness_real_managed_session_e2e"):
        _validate_bool_field(item, field)
    safe_scenarios = set(item.get("harness_safe_managed_session_scenarios") or ())
    if not safe_scenarios <= _HARNESS_SAFE_MANAGED_SESSION_SCENARIOS:
        raise ValueError(
            f"managed provider contract {provider}: harness_safe_managed_session_scenarios must contain only "
            f"{sorted(_HARNESS_SAFE_MANAGED_SESSION_SCENARIOS)}"
        )
    if item.get("support_tier") not in _SUPPORT_TIERS:
        raise ValueError(f"managed provider contract {provider}: support_tier must be one of {sorted(_SUPPORT_TIERS)}")
    proof_profiles = item.get("proof_profiles")
    if not isinstance(proof_profiles, dict):
        raise ValueError(f"managed provider contract {provider}: proof_profiles must be an object")
    if set(proof_profiles) != _PROOF_PROFILE_NAMES:
        raise ValueError(f"managed provider contract {provider}: proof_profiles must contain exactly {sorted(_PROOF_PROFILE_NAMES)}")
    for name, value in proof_profiles.items():
        if value not in _PROOF_PROFILE_VALUES:
            raise ValueError(f"managed provider contract {provider}: proof_profiles.{name} must be one of {sorted(_PROOF_PROFILE_VALUES)}")
    _validate_interaction_probes(item)
    _validate_slash_commands(item)


_SLASH_MODE_VALUES = frozenset({"run", "refuse"})
_REFUSED_BECAUSE = frozenset({"upstream_absent", "not_implemented", "policy_disabled"})


def _validate_upstream_watches(item: dict[str, Any]) -> None:
    """``upstream_watches``: the provider API a feature waits on, as Longhouse last reviewed it.

    ``{id: {feature, needs, surface: {key: [function names]}}}``. The provider nightly probes each candidate
    release (scripts/ci/provider_api_watch.py) and stays red while the observed surface differs from ``surface``.
    """

    provider = str(item.get("provider") or "<unknown>")
    watches = item.get("upstream_watches") or {}
    if not isinstance(watches, dict):
        raise ValueError(f"managed provider contract {provider}: upstream_watches must be an object")
    for watch_id, watch in watches.items():
        prefix = f"managed provider contract {provider}: upstream_watches.{watch_id}"
        if not isinstance(watch, dict) or set(watch) != {"feature", "needs", "surface"}:
            raise ValueError(f"{prefix} must have exactly feature, needs and surface")
        for key in ("feature", "needs"):
            if not isinstance(watch[key], str) or not watch[key].strip():
                raise ValueError(f"{prefix}.{key} must be a non-empty string")
        surface = watch["surface"]
        if (
            not isinstance(surface, dict)
            or not surface
            or not all(isinstance(names, list) and all(isinstance(name, str) for name in names) for names in surface.values())
        ):
            raise ValueError(f"{prefix}.surface must map each probed object to its list of function names")


_SLASH_CASE_KEYS = frozenset({"command", "args", "literal", "expect", "mid_turn", "note"})
_SLASH_CASE_EXPECTS = frozenset({"ran", "refused", "text"})


_SLASH_CONFIRMATIONS = frozenset({"provider_reply", "transcript", "none"})


_MID_TURN_ENTRY = re.compile(r"[A-Za-z0-9_\-:.]+(?: \*| \S.*)?")


def runs_mid_turn_entries(section: dict[str, Any], mode: str) -> list[str]:
    """The ``slash_commands.runs_mid_turn`` entries for ``mode``: a list covers both modes."""

    raw = section.get("runs_mid_turn") or []
    entries = raw.get(mode) or [] if isinstance(raw, dict) else raw
    return list(entries) if isinstance(entries, list) else []


def slash_runs_mid_turn(section: dict[str, Any], mode: str, name: str, args: str) -> bool:
    """Whether ``/name args`` is a command the provider runs inside a running turn in ``mode``.

    ``name`` matches any arguments or none, ``name *`` only with arguments, ``name args`` only those (any case).
    The Runtime Host and the engine read the same entries (routes_session_chat, codex_slash tests).
    """

    args = args.strip()
    for entry in runs_mid_turn_entries(section, mode):
        entry_name, _, entry_args = str(entry).partition(" ")
        if entry_name != name:
            continue
        if not entry_args or (entry_args == "*" and args) or entry_args.lower() == args.lower():
            return True
    return False


def _validate_slash_commands(item: dict[str, Any]) -> None:
    """``slash_commands``: how app-sent slash commands reach the provider.

    ``helm`` / ``console`` are ``run`` (the command runs as if typed) or
    ``refuse`` (the app is told why, from ``refuse_reason``). ``pickers`` are
    commands refused when sent with no argument. ``reads_leading_slash`` lists
    the modes whose input the provider reads for a leading slash itself (typed
    into its terminal, or a headless prompt that expands commands): there a
    ``//`` message whose text after the dropped slash is a command is refused.
    ``runs_mid_turn`` lists the commands the provider runs at once while a
    turn is running, without starting a model turn of its own; a send of one
    is delivered then instead of waiting for the turn boundary. A list covers
    both modes; ``{helm: [...], console: [...]}`` lists them per mode. Entry
    grammar (:func:`slash_runs_mid_turn`): ``name`` matches the command with
    any arguments or none, ``name *`` only with arguments, ``name args`` only
    those arguments (in any case).
    ``cases`` is the list the Terminal Truth ``slash_command`` scenario sends
    through the app route; a ``literal`` case is sent as ``//command args``,
    and ``expect: text`` means the model receives it with one slash dropped.
    A ``mid_turn`` case is sent while a turn is held running, and must be one
    of ``runs_mid_turn``.
    """

    provider = str(item.get("provider") or "<unknown>")
    prefix = f"managed provider contract {provider}: slash_commands"
    section = item.get("slash_commands")
    if not isinstance(section, dict):
        raise ValueError(f"{prefix} must be an object")
    unknown = set(section) - {
        "helm",
        "console",
        "refuse_reason",
        "refused_because",
        "upstream_watch",
        "unwatched_because",
        "pickers",
        "reads_leading_slash",
        "runs_mid_turn",
        "cases",
        "confirmation",
    }
    if unknown:
        raise ValueError(f"{prefix} has unknown keys {', '.join(sorted(unknown))}")
    # How the app learns the provider ran a command: provider_reply (the send
    # returns the provider's answer), transcript (the provider records the
    # command it recognized) or none. The app claims a command ran only on that
    # evidence; this says what it may wait for.
    if section.get("confirmation") not in _SLASH_CONFIRMATIONS:
        raise ValueError(f"{prefix}.confirmation must be one of {sorted(_SLASH_CONFIRMATIONS)}")
    for mode in ("helm", "console"):
        if section.get(mode) not in _SLASH_MODE_VALUES:
            raise ValueError(f"{prefix}.{mode} must be one of {sorted(_SLASH_MODE_VALUES)}")
    if "refuse" in (section.get("helm"), section.get("console")):
        reason = section.get("refuse_reason")
        if not isinstance(reason, str) or not reason.strip():
            raise ValueError(f"{prefix} refuses a mode but names no refuse_reason")
        # A refusal says whose gap it is, and one that waits on upstream says how Longhouse will notice
        # upstream catching up (scripts/ci/provider_api_watch.py), or why nothing can.
        because = section.get("refused_because")
        if because not in _REFUSED_BECAUSE:
            raise ValueError(f"{prefix}.refused_because must be one of {sorted(_REFUSED_BECAUSE)}")
        if because == "upstream_absent":
            watch = section.get("upstream_watch")
            unwatched = section.get("unwatched_because")
            if watch is not None and watch not in (item.get("upstream_watches") or {}):
                raise ValueError(f"{prefix}.upstream_watch {watch!r} is not in upstream_watches")
            if watch is None and not (isinstance(unwatched, str) and unwatched.strip()):
                raise ValueError(f"{prefix}: upstream_absent needs an upstream_watch, or unwatched_because saying why none can exist")
    elif any(key in section for key in ("refused_because", "upstream_watch", "unwatched_because")):
        raise ValueError(f"{prefix}: refused_because, upstream_watch and unwatched_because describe a refusal, and no mode refuses")
    _validate_upstream_watches(item)
    pickers = section.get("pickers")
    if not isinstance(pickers, list) or not all(isinstance(p, str) and p and not p.startswith("/") for p in pickers):
        raise ValueError(f"{prefix}.pickers must be a list of command names without the slash")
    reads = section.get("reads_leading_slash", [])
    if not isinstance(reads, list) or set(reads) - {"helm", "console"}:
        raise ValueError(f"{prefix}.reads_leading_slash must list modes from ['console', 'helm']")
    raw_mid_turn = section.get("runs_mid_turn", [])
    if isinstance(raw_mid_turn, dict) and set(raw_mid_turn) - {"helm", "console"}:
        raise ValueError(f"{prefix}.runs_mid_turn splits by mode with keys from ['console', 'helm'] only")
    for mode in ("helm", "console"):
        entries = runs_mid_turn_entries(section, mode)
        if not all(isinstance(entry, str) and _MID_TURN_ENTRY.fullmatch(entry) for entry in entries):
            raise ValueError(f"{prefix}.runs_mid_turn entries are `name`, `name *` or `name args`, without the slash")
        if entries and section.get(mode) != "run":
            raise ValueError(f"{prefix}.runs_mid_turn lists {mode} commands, and {mode} refuses every command")
    cases = section.get("cases")
    if not isinstance(cases, list) or not cases:
        raise ValueError(f"{prefix}.cases must be a non-empty list")
    for index, case in enumerate(cases):
        if not isinstance(case, dict) or set(case) - _SLASH_CASE_KEYS:
            raise ValueError(f"{prefix}.cases[{index}] must be an object with keys from {sorted(_SLASH_CASE_KEYS)}")
        if not isinstance(case.get("command"), str) or not case["command"] or case["command"].startswith("/"):
            raise ValueError(f"{prefix}.cases[{index}].command must be a command name without the slash")
        if case.get("expect") not in _SLASH_CASE_EXPECTS:
            raise ValueError(f"{prefix}.cases[{index}].expect must be one of {sorted(_SLASH_CASE_EXPECTS)}")
        if (case.get("expect") == "text") != bool(case.get("literal")) and case.get("expect") != "refused":
            raise ValueError(f"{prefix}.cases[{index}]: expect text is for a literal case, and a literal never runs")
        if case.get("mid_turn"):
            args = str(case.get("args") or "")
            listed = any(slash_runs_mid_turn(section, mode, case["command"], args) for mode in ("helm", "console"))
            if case.get("expect") != "ran" or not listed:
                raise ValueError(f"{prefix}.cases[{index}]: a mid_turn case is a command in runs_mid_turn that runs")


def _validate_interaction_probes(item: dict[str, Any]) -> None:
    provider = str(item.get("provider") or "<unknown>")
    probes = item.get("interaction_probes")
    if not isinstance(probes, list) or not probes:
        raise ValueError(f"managed provider contract {provider}: interaction_probes must be a non-empty list")
    required_keys = {
        "probe_id",
        "surface",
        "input_sequence",
        "acknowledgement_oracle",
        "native_sources",
        "raw_markers",
        "raw_output_markers",
        "expected_interaction_kind",
        "expected_title_eligibility",
        "expected_turn",
        "changes_provider_state",
        "source_surface",
        "state_mutation_scope",
        "evidence_class",
        "disposition",
        "canary",
    }
    seen: set[str] = set()
    for probe in probes:
        if not isinstance(probe, dict):
            raise ValueError(f"managed provider contract {provider}: interaction_probes entries must be objects")
        missing = required_keys - set(probe)
        if missing:
            raise ValueError(f"managed provider contract {provider}: interaction probe is missing {', '.join(sorted(missing))}")
        for field in (
            "probe_id",
            "surface",
            "acknowledgement_oracle",
            "expected_interaction_kind",
            "source_surface",
            "state_mutation_scope",
            "evidence_class",
            "disposition",
            "canary",
        ):
            if not isinstance(probe[field], str) or not probe[field].strip():
                raise ValueError(f"managed provider contract {provider}: interaction probe {field} must be a non-empty string")
        probe_id = str(probe["probe_id"])
        if probe_id in seen:
            raise ValueError(f"managed provider contract {provider}: duplicate interaction probe {probe_id!r}")
        seen.add(probe_id)
        if probe["surface"] not in _INTERACTION_PROBE_SURFACES:
            raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id} has unknown surface {probe['surface']!r}")
        for field in ("input_sequence", "native_sources", "raw_markers", "raw_output_markers"):
            value = probe[field]
            if not isinstance(value, list) or not all(isinstance(entry, str) and entry.strip() for entry in value):
                raise ValueError(
                    f"managed provider contract {provider}: interaction probe {probe_id}.{field} must be a non-empty string list"
                )
        if probe["expected_interaction_kind"] not in _INTERACTION_PROBE_KINDS:
            raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id} has unknown interaction kind")
        if probe["source_surface"] not in _INTERACTION_PROBE_SURFACES:
            raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id} has unknown source surface")
        if not isinstance(probe["expected_title_eligibility"], bool):
            raise ValueError(
                f"managed provider contract {provider}: interaction probe {probe_id}.expected_title_eligibility must be boolean"
            )
        for field in ("expected_turn", "changes_provider_state"):
            if probe[field] is not None and not isinstance(probe[field], bool):
                raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id}.{field} must be boolean or null")
        if probe["evidence_class"] not in _INTERACTION_PROBE_EVIDENCE_CLASSES:
            raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id}.evidence_class is invalid")
        if probe["disposition"] not in _INTERACTION_PROBE_DISPOSITIONS:
            raise ValueError(f"managed provider contract {provider}: interaction probe {probe_id}.disposition is invalid")
    _validate_release_channel(item)


def _validate_release_channel(item: dict[str, Any]) -> None:
    provider = str(item.get("provider") or "<unknown>")
    release = item.get("release_channel")
    if not isinstance(release, dict):
        raise ValueError(f"managed provider contract {provider}: release_channel must be an object")
    expected_keys = {"channel", "coordinate", "version_discovery", "verification", "platform_artifacts"}
    if set(release) != expected_keys:
        raise ValueError(f"managed provider contract {provider}: release_channel must contain exactly {sorted(expected_keys)}")
    channel = release.get("channel")
    if channel not in _RELEASE_CHANNELS:
        raise ValueError(f"managed provider contract {provider}: release_channel.channel must be one of {sorted(_RELEASE_CHANNELS)}")
    for field in ("coordinate", "version_discovery", "verification"):
        if not isinstance(release.get(field), str) or not str(release[field]).strip():
            raise ValueError(f"managed provider contract {provider}: release_channel.{field} must be a non-empty string")
    if release["version_discovery"] not in _RELEASE_VERSION_DISCOVERY:
        raise ValueError(
            f"managed provider contract {provider}: release_channel.version_discovery must be one of {sorted(_RELEASE_VERSION_DISCOVERY)}"
        )
    if release["verification"] not in _RELEASE_VERIFICATION:
        raise ValueError(
            f"managed provider contract {provider}: release_channel.verification must be one of {sorted(_RELEASE_VERIFICATION)}"
        )
    expected_discovery, expected_verification = _RELEASE_CHANNEL_POLICY[channel]
    if (release["version_discovery"], release["verification"]) != (expected_discovery, expected_verification):
        raise ValueError(f"managed provider contract {provider}: release_channel policy is internally inconsistent")
    artifacts = release.get("platform_artifacts")
    if not isinstance(artifacts, dict):
        raise ValueError(f"managed provider contract {provider}: release_channel.platform_artifacts must be an object")
    unknown_platforms = set(artifacts) - _PLATFORM_ARTIFACT_KEYS
    if unknown_platforms:
        raise ValueError(
            f"managed provider contract {provider}: release_channel.platform_artifacts has unknown platforms {sorted(unknown_platforms)}"
        )
    if not all(
        (isinstance(value, str) and value.strip())
        or (
            isinstance(value, list)
            and value
            and len(value) == len(set(value))
            and all(isinstance(entry, str) and entry.strip() for entry in value)
        )
        for value in artifacts.values()
    ):
        raise ValueError(
            f"managed provider contract {provider}: release_channel.platform_artifacts values must be "
            "non-empty strings or unique non-empty string lists"
        )
    if channel == "observed_only" and artifacts:
        raise ValueError(f"managed provider contract {provider}: observed_only release channels cannot declare platform artifacts")
    if channel != "observed_only" and not artifacts:
        raise ValueError(f"managed provider contract {provider}: staged release channels require platform artifacts")


def _validate_capability_string(prefix: str, payload: dict[str, Any], field: str) -> None:
    if not isinstance(payload.get(field), str) or not str(payload[field]).strip():
        raise ValueError(f"{prefix}.{field} must be a non-empty string")


@lru_cache(maxsize=1)
def managed_provider_contract_manifest() -> dict[str, Any]:
    contract_path = Path(__file__).resolve().parents[1] / "config" / "managed_provider_contracts.json"
    payload = json.loads(contract_path.read_text(encoding="utf-8"))
    return validate_generated_contract_manifest(payload)


def _validated_contract_items(payload: dict[str, Any]) -> list[dict[str, Any]]:
    if not isinstance(payload, dict):
        raise ValueError("managed provider contract manifest root must be an object")
    if payload.get("schema_version") != 1:
        raise ValueError("managed provider contract manifest schema_version must be 1")
    providers = payload.get("providers")
    if not isinstance(providers, list):
        raise ValueError("managed provider contract manifest must contain providers[]")
    items: list[dict[str, Any]] = []
    for item in providers:
        if not isinstance(item, dict):
            raise ValueError("managed provider contract provider entries must be objects")
        for field in _REQUIRED_STRING_FIELDS:
            _validate_string_field(item, field)
        for field in _NULLABLE_STRING_FIELDS:
            if item.get(field) is not None:
                _validate_string_field(item, field)
        if "provider_cli_env" in item and item["provider_cli_env"] is not None:
            _validate_string_field(item, "provider_cli_env")
        for field in _REQUIRED_BOOL_FIELDS:
            _validate_bool_field(item, field)
        for field in _STRING_LIST_FIELDS:
            _validate_string_list_field(item, field)
        _validate_operation_evidence(item)
        _validate_machine_control_supports(item)
        _validate_sign_in(item)
        _validate_auth_probe(item)
        _validate_capabilities(item)
        _validate_transcript_signals(item)
        _validate_live_stream_signals(item)
        _validate_factory_contract(item)
        items.append(deepcopy(item))
    return items


def normalize_contract_manifest(
    payload: dict[str, Any],
    *,
    source_root: Path | None = None,
) -> dict[str, Any]:
    items: list[dict[str, Any]] = []
    validated_items = _validated_contract_items(payload)
    surfaces = _validate_transcript_signal_surfaces(payload, validated_items)
    if source_root is None:
        _validate_signal_golden_fixtures(validated_items, surfaces, source_root=contract_source_root())
    for item in validated_items:
        normalized_item = deepcopy(item)
        # A manifest seeded from an older JSON may still carry the stored key.
        normalized_item.pop("adapter_digest", None)
        # adapter_digest is computed from adapter_sources when a proof is
        # produced, never stored: storing it churned this manifest on every
        # adapter edit. Hashing here still fails on a missing source.
        _adapter_digest(item, source_root=source_root)
        for entry in normalized_item.get("operation_evidence", {}).values():
            proof = entry.get("required_assertions")
            if proof is None:
                continue
            entry.update(proof_backed_operation_evidence(proof))
            for assertion in proof:
                assertion["oracle_digest"] = _source_digest(
                    provider=str(item["provider"]),
                    raw_path=str(assertion["oracle_source"]),
                    label="oracle source",
                    source_root=source_root,
                )
        for declaration in normalized_item.get("capabilities", {}).values():
            for assertion in declaration.get("required_assertions", []):
                assertion["oracle_digest"] = _source_digest(
                    provider=str(item["provider"]),
                    raw_path=str(assertion["oracle_source"]),
                    label="oracle source",
                    source_root=source_root,
                )
        items.append(normalized_item)
    result: dict[str, Any] = {"schema_version": 1}
    if surfaces is not None:
        result["transcript_signal_surfaces"] = surfaces
    result["providers"] = items
    return result


def validate_generated_contract_manifest(payload: dict[str, Any]) -> dict[str, Any]:
    """Validate generated digests without requiring repository source files."""

    items = _validated_contract_items(payload)
    surfaces = _validate_transcript_signal_surfaces(payload, items)
    for item in items:
        provider = str(item["provider"])
        if "adapter_digest" in item:
            raise ValueError(f"managed provider contract {provider}: adapter_digest is computed from adapter_sources, never stored")
        proven = [entry.get("required_assertions") or [] for entry in item.get("operation_evidence", {}).values()]
        declared = [declaration.get("required_assertions", []) for declaration in item.get("capabilities", {}).values()]
        for assertions in (*proven, *declared):
            for assertion in assertions:
                oracle_digest = assertion.get("oracle_digest")
                if not _is_sha256_digest(oracle_digest):
                    raise ValueError(f"managed provider contract {provider}: oracle_digest must be a SHA-256 hex digest")
    result: dict[str, Any] = {"schema_version": 1}
    if surfaces is not None:
        result["transcript_signal_surfaces"] = surfaces
    result["providers"] = items
    return result


def render_contract_manifest_json(payload: dict[str, Any], *, source_root: Path | None = None) -> str:
    return json.dumps(normalize_contract_manifest(payload, source_root=source_root), indent=2, ensure_ascii=False) + "\n"


@lru_cache(maxsize=1)
def managed_provider_contract_items() -> tuple[dict[str, Any], ...]:
    providers = managed_provider_contract_manifest().get("providers")
    if not isinstance(providers, list):
        raise ValueError("managed provider contract manifest must contain providers[]")
    items: list[dict[str, Any]] = []
    for item in providers:
        if not isinstance(item, dict):
            raise ValueError("managed provider contract provider entries must be objects")
        items.append(dict(item))
    return tuple(items)


def managed_provider_contract_entry_digest(provider: str) -> str:
    item = next((item for item in managed_provider_contract_items() if item.get("provider") == provider), None)
    if item is None:
        raise ValueError(f"unknown managed provider: {provider}")
    encoded = json.dumps(item, ensure_ascii=False, separators=(",", ":"), sort_keys=True).encode()
    return hashlib.sha256(encoded).hexdigest()


def contract_source_root() -> Path:
    """Where adapter sources are read: ``LONGHOUSE_SOURCE_ROOT`` or this checkout.

    The override existed for the provider factory (retired 2026-11-21), whose
    verifier bundle held only pinned files; only a test sets it now.
    """

    override = os.environ.get("LONGHOUSE_SOURCE_ROOT")
    return Path(override) if override else Path(__file__).resolve().parents[3]


def adapter_sources_digest(provider: str, adapter_sources: tuple[str, ...] | list[str]) -> str:
    """SHA-256 over a provider's adapter sources, read from ``contract_source_root()``."""

    return _adapter_digest({"provider": provider, "adapter_sources": list(adapter_sources)})


def _adapter_digest(item: dict[str, Any], *, source_root: Path | None = None) -> str:
    provider = str(item.get("provider") or "<unknown>")
    root = source_root or contract_source_root()
    digest = hashlib.sha256()
    for raw_path in item.get("adapter_sources") or ():
        relative = Path(str(raw_path))
        if relative.is_absolute() or ".." in relative.parts:
            raise ValueError(f"managed provider contract {provider}: unsafe adapter source {raw_path!r}")
        path = root / relative
        if not path.is_file():
            raise ValueError(f"managed provider contract {provider}: adapter source not found: {raw_path}")
        digest.update(str(relative).encode())
        digest.update(b"\0")
        digest.update(path.read_bytes())
        digest.update(b"\0")
    return digest.hexdigest()


def _source_digest(*, provider: str, raw_path: str, label: str, source_root: Path | None = None) -> str:
    relative = Path(raw_path)
    if relative.is_absolute() or ".." in relative.parts:
        raise ValueError(f"managed provider contract {provider}: unsafe {label} {raw_path!r}")
    path = (source_root or contract_source_root()) / relative
    if not path.is_file():
        raise ValueError(f"managed provider contract {provider}: {label} not found: {raw_path}")
    return hashlib.sha256(path.read_bytes()).hexdigest()
