"""Codex adapter and evidence normalization for the universal provider harness."""

from __future__ import annotations

import hashlib
import os
import shlex
from pathlib import Path
from typing import Any
from typing import Mapping

import httpx

from zerg.provider_contract.managed_provider_contracts import contract_for_provider
from zerg.qa.repo_root import default_repo_root
from zerg.qa.served_control import PNG_1X1
from zerg.qa.served_control import frame_without_grant
from zerg.qa.served_control import grant_matches_lease
from zerg.qa.served_control import served_control_session
from zerg.qa.universal_agent_harness import STATUS_BLOCKED
from zerg.qa.universal_agent_harness import STATUS_FAIL
from zerg.qa.universal_agent_harness import STATUS_PASS
from zerg.qa.universal_agent_harness import STATUS_UNSUPPORTED_GAP
from zerg.qa.universal_agent_harness import EvidencePackage
from zerg.qa.universal_agent_harness import UniversalProviderAdapter
from zerg.qa.universal_agent_harness import _clean_optional_str
from zerg.qa.universal_agent_harness import _uniform_operation_evidence
from zerg.qa.universal_agent_harness import register_adapter


def _build_codex_managed_local_attach_command(session_id: str) -> str:
    """Build the native Codex managed-local attach command contract."""

    path_export = (
        'export PATH="$HOME/.local/bin:$HOME/bin:/opt/homebrew/bin:/opt/homebrew/sbin:'
        '/usr/local/bin:/usr/local/sbin:/home/linuxbrew/.linuxbrew/bin:/home/linuxbrew/.linuxbrew/sbin:$PATH"'
    )
    prelude = (
        f"{path_export}; "
        "if ! command -v longhouse-engine >/dev/null 2>&1 || ! command -v codex >/dev/null 2>&1; then "
        "source ~/.zshrc >/dev/null 2>&1 || true; fi"
    )
    inner_parts = [
        prelude,
        'engine="$(command -v longhouse-engine || true)"',
        '[ -n "$engine" ] || { echo "longhouse-engine is not available" >&2; exit 12; }',
        f'exec "$engine" codex-bridge attach --session-id {shlex.quote(session_id)}',
    ]
    return f"zsh -lc {shlex.quote('; '.join(inner_parts))}"


def _first_codex_thread_id(artifact: Mapping[str, Any]) -> str | None:
    canaries = dict(artifact.get("canaries") or {})
    for name in ("managed_cold_resume", "managed_tui_attach", "managed_live_send", "managed_live_interrupt"):
        canary = canaries.get(name)
        if isinstance(canary, Mapping):
            thread_id = _clean_optional_str(canary.get("provider_thread_id") or canary.get("thread_id"))
            if thread_id:
                return thread_id
    return None


def codex_provider_release_raw_events(artifact: Mapping[str, Any]) -> list[dict[str, Any]]:
    canaries = dict(artifact.get("canaries") or {})
    managed_cold_resume = dict(canaries.get("managed_cold_resume") or {})
    managed_tui = dict(canaries.get("managed_tui_attach") or {})
    provider_session_id = _first_codex_thread_id(artifact) or "codex-managed-session-e2e"
    rows: list[dict[str, Any]] = []
    if managed_cold_resume:
        rows.append(
            {
                "type": "session_start",
                "role": "system",
                "text": "Codex resumed a provider thread under a new managed run and connection.",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_cold_resume",
                "thread_id": managed_cold_resume.get("provider_thread_id"),
                "status": managed_cold_resume.get("status"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    if managed_tui:
        rows.append(
            {
                "type": "session_start",
                "role": "system",
                "text": "Codex managed TUI bridge attached to a provider thread.",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_tui_attach",
                "thread_id": managed_tui.get("thread_id"),
                "status": managed_tui.get("status"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    if not rows:
        rows.append(
            {
                "type": "system",
                "role": "system",
                "text": "Codex managed-session e2e canary produced no runnable managed bridge rows.",
                "provider_session_id": provider_session_id,
                "source_canary": "codex_provider_release_canary",
                "status": artifact.get("verdict"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    return rows


def codex_interrupt_cancel_raw_events(artifact: Mapping[str, Any]) -> list[dict[str, Any]]:
    canaries = dict(artifact.get("canaries") or {})
    interrupt = dict(canaries.get("managed_live_interrupt") or {})
    provider_session_id = _first_codex_thread_id(artifact) or "codex-interrupt-cancel"
    rows: list[dict[str, Any]] = []
    marker = interrupt.get("marker")
    if interrupt:
        rows.append(
            {
                "type": "user",
                "role": "user",
                "text": f"Codex managed live-interrupt canary turn started: {marker or 'marker-unavailable'}",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_live_interrupt",
                "thread_id": interrupt.get("thread_id"),
                "state_file": interrupt.get("state_file"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
        rows.append(
            {
                "type": "interrupt",
                "role": "system",
                "text": f"Codex interrupt result: {interrupt.get('last_turn_status')}",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_live_interrupt",
                "last_turn_status": interrupt.get("last_turn_status"),
                "status": interrupt.get("status"),
                "failure_code": interrupt.get("failure_code"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    return rows


def codex_live_token_streaming_raw_events(artifact: Mapping[str, Any]) -> list[dict[str, Any]]:
    canaries = dict(artifact.get("canaries") or {})
    live_send = dict(canaries.get("managed_live_send") or {})
    provider_session_id = _first_codex_thread_id(artifact) or "codex-live-token-streaming"
    marker = str(live_send.get("marker") or "marker-unavailable")
    rows: list[dict[str, Any]] = []
    if live_send:
        rows.append(
            {
                "type": "user",
                "role": "user",
                "text": f"Reply exactly {marker} and nothing else.",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_live_send",
                "thread_id": live_send.get("thread_id"),
                "state_file": live_send.get("state_file"),
                "thread_path": live_send.get("thread_path"),
                "send_summary": live_send.get("send_summary"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
        rows.append(
            {
                "type": "assistant",
                "role": "assistant",
                "text": marker if live_send.get("status") == STATUS_PASS else "",
                "provider_session_id": provider_session_id,
                "source_canary": "managed_live_send",
                "thread_id": live_send.get("thread_id"),
                "thread_path": live_send.get("thread_path"),
                "marker_found": live_send.get("status") == STATUS_PASS,
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    return rows


def codex_tool_call_result_raw_events(artifact: Mapping[str, Any]) -> list[dict[str, Any]]:
    canaries = dict(artifact.get("canaries") or {})
    tool = dict(canaries.get("codex_real_tool_result_shape") or {})
    provider_session_id = _first_codex_thread_id(artifact) or "codex-tool-call-result"
    command_event = tool.get("matching_command_event")
    command_event = command_event if isinstance(command_event, Mapping) else {}
    done_event = tool.get("done_text_event")
    done_event = done_event if isinstance(done_event, Mapping) else {}
    tool_call_id = str(command_event.get("id") or "codex-real-tool-result-shape")
    command = command_event.get("command") or tool.get("command")
    output = command_event.get("aggregated_output")
    if output is None and tool.get("output_exact_match"):
        output = f"{tool.get('marker', 'marker-unavailable')}\n"
    rows: list[dict[str, Any]] = []
    if tool:
        rows.append(
            {
                "type": "assistant",
                "role": "assistant",
                "text": "Codex requested a shell command through the real-tool canary.",
                "provider_session_id": provider_session_id,
                "source_canary": "codex_real_tool_result_shape",
                "tool_name": "shell",
                "tool_input_json": {"command": command},
                "tool_call_id": tool_call_id,
                "command_status": tool.get("command_status") or command_event.get("status"),
                "command_exit_code": tool.get("command_exit_code") or command_event.get("exit_code"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
        rows.append(
            {
                "type": "tool",
                "role": "tool",
                "text": str(output or ""),
                "provider_session_id": provider_session_id,
                "source_canary": "codex_real_tool_result_shape",
                "tool_name": "shell",
                "tool_output_text": str(output or ""),
                "tool_call_id": tool_call_id,
                "command_exact_match": tool.get("command_exact_match"),
                "output_exact_match": tool.get("output_exact_match"),
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    if done_event or tool.get("status") == "pass":
        rows.append(
            {
                "type": "assistant",
                "role": "assistant",
                "text": str(done_event.get("text") or "DONE"),
                "provider_session_id": provider_session_id,
                "source_canary": "codex_real_tool_result_shape",
                "evidence_origin": "codex_provider_release_canary",
            }
        )
    return rows


def codex_live_token_streaming_operation_evidence(artifact: Mapping[str, Any]) -> dict[str, dict[str, Any]]:
    live_send = dict(dict(artifact.get("canaries") or {}).get("managed_live_send") or {})
    return _uniform_operation_evidence(
        passed=live_send.get("status") == "pass",
        level="live_token",
        canary="managed_live_send",
        default_failure_code="codex_live_token_streaming_failed",
        operations=("send_input", "live_token_behavior"),
        raw_failure_code=live_send.get("failure_code"),
        seed=artifact.get("operation_evidence"),
    )


def codex_tool_call_result_operation_evidence(artifact: Mapping[str, Any]) -> dict[str, dict[str, Any]]:
    tool = dict(dict(artifact.get("canaries") or {}).get("codex_real_tool_result_shape") or {})
    return _uniform_operation_evidence(
        passed=tool.get("status") == "pass",
        level="live_token",
        canary="codex_real_tool_result_shape",
        default_failure_code="codex_tool_call_result_failed",
        operations=("tool_call_result",),
        raw_failure_code=tool.get("failure_code"),
        seed=artifact.get("operation_evidence"),
    )


def _codex_canary_credentials_gap(artifact: Mapping[str, Any], canary_names: tuple[str, ...]) -> list[str]:
    canaries = dict(artifact.get("canaries") or {})
    missing: set[str] = set()
    for name in canary_names:
        canary = canaries.get(name)
        if not isinstance(canary, Mapping):
            continue
        if canary.get("failure_code") != "managed_bridge_credentials_missing":
            continue
        values = canary.get("missing")
        if isinstance(values, list):
            missing.update(str(value) for value in values if str(value))
    return sorted(missing)


def _codex_managed_bridge_credentials_gap(artifact: Mapping[str, Any]) -> list[str]:
    return _codex_canary_credentials_gap(artifact, ("managed_tui_attach", "managed_cold_resume"))


@register_adapter("codex")
class CodexOpenAIHarnessAdapter(UniversalProviderAdapter):
    """Codex/OpenAI concrete adapter for the universal Longhouse action contract.

    Phase 3 of retired provider-factory-coherence spec ("split the
    adapter"): fourth and final provider extraction slice (after
    Antigravity, OpenCode, Claude), per Hatch Sol design review
    2026-07-28. Deliberately done last -- largest and most
    launch-critical provider path.
    """

    def conversation_reset(self, package: EvidencePackage) -> dict[str, Any]:
        from zerg.qa.conversation_reset import consume_live_reset_artifact

        return consume_live_reset_artifact(self, package, provider="codex") or super().conversation_reset(package)

    def permission_prompt(self, package: EvidencePackage) -> dict[str, Any]:
        binary, binary_error = self._require_binary(package, "permission_prompt")
        if binary_error is not None:
            return binary_error

        from zerg.qa.codex_provider_release_canary import run_codex_provider_release_canary

        canary_evidence_root = package.path("raw", "codex-permission-canary-evidence")
        canary_artifact_path = package.path("raw", "codex-provider-release-canary.json")
        canary_args: dict[str, Any] = {
            "codex_bin": str(binary),
            "artifact": canary_artifact_path,
            "evidence_root": canary_evidence_root,
            "repo_root": default_repo_root(),
            "source_review_status": "pass",
            "skip_static_contract": True,
        }
        engine = os.environ.get("LONGHOUSE_ENGINE_BIN")
        if engine:
            canary_args.update(engine=engine, run_fake_app_server_binary=True)
        else:
            canary_args["run_fake_app_server"] = True
        canary_artifact = run_codex_provider_release_canary(canary_args)
        if not canary_artifact_path.is_file():
            package.write_json("raw/codex-provider-release-canary.json", canary_artifact)
        package.write_json("raw/codex-provider-release-canary-inline.json", canary_artifact)
        operation_evidence = self._operation_evidence_map(canary_artifact.get("operation_evidence"))
        permission = dict(operation_evidence.get("permission_prompt") or {})
        verdict = str(canary_artifact.get("verdict") or "red")
        passed = verdict == "green" and permission.get("status") == STATUS_PASS
        payload = {
            "status": STATUS_PASS if passed else STATUS_FAIL,
            "scenario": "permission_prompt",
            "provider_version": canary_artifact.get("provider_version"),
            "codex_canary_artifact_path": str(canary_artifact_path),
            "codex_canary_evidence_root": str(canary_evidence_root),
            "codex_canary_verdict": verdict,
            "source_artifact_kind": canary_artifact.get("artifact_kind"),
            "synthetic": False,
            "operation_evidence": {
                "permission_prompt": permission
                or {
                    "status": STATUS_FAIL,
                    "level": "none",
                    "canary": "codex_fake_app_server_permission_approval",
                    "failure_code": "codex_permission_prompt_evidence_missing",
                }
            },
            "proof_scope": "codex_fake_app_server_permission_approval",
            "next": "Promote with a live held-permission Codex provider canary.",
        }
        if not passed:
            payload["failure_code"] = canary_artifact.get("failure_code") or "codex_permission_prompt_failed"
            payload["message"] = "Codex fake app-server permission prompt canary did not pass."
        package.write_json("assertions/permission_prompt.json", payload)
        return payload

    def steer_active_turn(self, package: EvidencePackage) -> dict[str, Any]:
        """Steer a running Codex turn through the served input route.

        A Runtime Host child answers ``POST /api/sessions/{id}/input`` with
        ``intent=steer`` (and the multipart form for an image). The turn is
        marked running through the runtime events a provider reports, and a
        fake machine on the control WebSocket receives the ``session.steer_text``
        frames and acknowledges them like the engine does.
        """

        contract = contract_for_provider("codex")
        steer_text = "Longhouse universal Codex steer transport proof."
        image_text = "Longhouse universal Codex steer image proof."
        image_sha256 = hashlib.sha256(PNG_1X1).hexdigest()

        def engine_ack(_frame: Mapping[str, Any]) -> Mapping[str, Any]:
            return {"ok": True, "result": {"exit_code": 0, "stdout": "", "stderr": ""}}

        with served_control_session(
            provider="codex",
            workspace=package.path("workspace"),
            command_types=("session.steer_text",),
            responder=engine_ack,
        ) as served:
            activity_before = served.activity_state()
            text_response = served.post_input(text=steer_text, intent="steer", client_request_id="universal-codex-steer")
            image_response = served.post_input_with_image(text=image_text, intent="steer", client_request_id="universal-codex-steer-image")
            frames = [dict(frame) for frame in served.commands]
            lease_rows = served.lease_rows()
            session_id = served.session_id

        def body_of(response: httpx.Response) -> dict[str, Any]:
            try:
                parsed = response.json()
            except ValueError:
                return {}
            return parsed if isinstance(parsed, dict) else {}

        text_body, image_body = body_of(text_response), body_of(image_response)
        text_frame = frames[0] if frames else {}
        image_frame = frames[1] if len(frames) > 1 else {}
        text_payload = frame_without_grant(text_frame)
        image_payload = frame_without_grant(image_frame)
        image_attachments = image_payload.pop("attachments", None) or []
        attachment = image_attachments[0] if len(image_attachments) == 1 else {}
        blob_url = f"/api/agents/sessions/{session_id}/inputs/{image_body.get('live_input_id')}/attachments/{attachment.get('id')}/blob"
        steer_receipts = {str(item.get("client_request_id")): item for item in (image_body.get("queued") or []) if isinstance(item, dict)}
        assertions = {
            "command_dispatched": len(frames) == 2,
            "command_type_matches": bool(frames) and all(frame.get("command_type") == "session.steer_text" for frame in frames),
            "payload_matches": (
                text_payload == {"provider": "codex", "text": steer_text, "intent": "steer"}
                and image_payload == {"provider": "codex", "text": image_text, "intent": "steer"}
                and attachment.get("mime_type") == "image/png"
                and attachment.get("sha256") == image_sha256
                and attachment.get("blob_url") == blob_url
                and grant_matches_lease(text_frame, lease_rows)
                and grant_matches_lease(image_frame, lease_rows)
            ),
            "provider_is_codex": all((frame.get("payload") or {}).get("provider") == "codex" for frame in frames) and bool(frames),
            "transport_is_codex_app_server": (
                contract is not None
                and contract.managed_transport is not None
                and contract.managed_transport.value == "codex_app_server"
                and {row[3] for row in lease_rows} == {contract.control_plane}
            ),
            "result_ok": text_response.status_code == 200
            and image_response.status_code == 200
            and text_body.get("outcome") == "sent"
            and image_body.get("outcome") == "sent",
            # The route reports a steer delivered only when the machine's reply carries exit code 0.
            "exit_code_zero": all(
                steer_receipts.get(request_id, {}).get("delivery_status") == "delivered"
                for request_id in ("universal-codex-steer", "universal-codex-steer-image")
            ),
            "steer_entered_running_turn": activity_before in {"thinking", "executing"},
        }
        passed = all(assertions.values())
        raw_path = package.write_json(
            "raw/codex-steer-dispatch.json",
            {
                "activity_state_before": activity_before,
                "calls": frames,
                "responses": {
                    "text": {"http_status": text_response.status_code, "body": text_body},
                    "image": {"http_status": image_response.status_code, "body": image_body},
                },
                "assertions": assertions,
            },
        )
        operations = {
            "steer_active_turn": {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "level": "hermetic",
                "canary": "codex_managed_local_steer_dispatch",
                "failure_code": None if passed else "codex_steer_dispatch_failed",
                "source": "POST /api/sessions/{id}/input and /inputs-multipart (intent=steer) on a served Runtime Host",
            }
        }
        payload = self._write_session_projection(
            package,
            raw_events=(
                {
                    "type": "user",
                    "role": "user",
                    "text": steer_text,
                    "provider_session_id": "codex-steer-transport-session",
                    "source_canary": "codex_managed_local_steer_dispatch",
                    "intent": "steer",
                    "evidence_origin": "managed_local_control_transport_proof",
                },
            ),
            operations=operations,
            provider_session_id="codex-steer-transport-session",
        )
        payload.update(
            {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "scenario": "steer_active_turn",
                "assertions": assertions,
                "raw_steer_dispatch_path": str(raw_path),
                "proof_scope": "codex_managed_local_steer_dispatch",
                "synthetic": False,
            }
        )
        if not passed:
            payload["failure_code"] = "codex_steer_dispatch_failed"
            payload["message"] = "Codex managed-local steer dispatch did not pass."
        package.write_json("assertions/steer_active_turn.json", payload)
        return payload

    def interrupt_cancel(self, package: EvidencePackage) -> dict[str, Any]:
        binary, binary_error = self._require_binary(package, "interrupt_cancel")
        if binary_error is not None:
            return binary_error

        from zerg.qa import codex_helm_interrupt
        from zerg.qa.codex_provider_release_canary import CODEX_AGENTS_TOKEN_ENV
        from zerg.qa.codex_provider_release_canary import CODEX_API_URL_ENV
        from zerg.qa.codex_provider_release_canary import run_codex_provider_release_canary

        canary_evidence_root = package.path("raw", "codex-interrupt-canary-evidence")
        canary_artifact_path = package.path("raw", "codex-provider-release-canary.json")

        # Stage 1: bridge credentials, checked BEFORE touching the process
        # environment -- mirrors codex_provider_release_canary's own
        # _managed_bridge_credentials_gap predicate (a preflight check, not
        # the post-execution artifact parse _codex_canary_credentials_gap
        # does). Missing either falls back to the existing hermetic dispatch
        # proof, exactly as before Phase 2, "closing the observation gap"
        # (retired provider-factory-coherence spec) -- just decided earlier,
        # so the canary (and any environment isolation) is never invoked at
        # all on this path, per Hatch Sol review.
        bridge_credentials_gap = [
            flag
            for flag, env_name in (("--api-url", CODEX_API_URL_ENV), ("--agents-token", CODEX_AGENTS_TOKEN_ENV))
            if not os.environ.get(env_name)
        ]
        if bridge_credentials_gap:
            return self._run_codex_interrupt_dispatch_proof(
                package,
                credentials_gap=bridge_credentials_gap,
                canary_artifact_path=canary_artifact_path,
                canary_evidence_root=canary_evidence_root,
                source_artifact_kind=None,
            )

        # Stage 2: the strict-lane inputs the release lane itself requires
        # (codex_helm_interrupt._required_environment()) before it will ever
        # replace the environment or start a live interrupt. Missing here is
        # BLOCKED, not the hermetic fallback -- bridge credentials exist, so
        # this is a genuine gap in the isolated-run inputs, not "no live
        # credentials at all."
        strict_values, strict_missing = codex_helm_interrupt._required_environment()  # noqa: SLF001
        if strict_missing:
            payload = {
                "status": STATUS_BLOCKED,
                "scenario": "interrupt_cancel",
                "failure_code": "codex_helm_strict_environment_missing",
                "message": "Strict Codex helm-interrupt isolation inputs are missing.",
                "missing": sorted(strict_missing),
            }
            package.write_json("assertions/interrupt_cancel.json", payload)
            return payload

        engine = Path(strict_values[codex_helm_interrupt.ENGINE_ENV])
        try:
            engine_identity = codex_helm_interrupt._file_identity(  # noqa: SLF001
                engine, label=codex_helm_interrupt.ENGINE_ENV, executable=True
            )
            _package_root_path, package_identity, _package_members = codex_helm_interrupt._package_identity(  # noqa: SLF001
                strict_values[codex_helm_interrupt.PACKAGE_ROOT_ENV], binary
            )
        except codex_helm_interrupt.identity_bridge.RequestError as exc:
            payload = {
                "status": STATUS_BLOCKED,
                "scenario": "interrupt_cancel",
                "failure_code": "codex_helm_strict_identity_invalid",
                "message": str(exc),
            }
            package.write_json("assertions/interrupt_cancel.json", payload)
            return payload

        def _operation(canary_root: Path, provider_bin: Path) -> dict[str, Any]:
            return run_codex_provider_release_canary(
                {
                    "codex_bin": str(provider_bin),
                    "engine": str(engine),
                    "artifact": canary_artifact_path,
                    "evidence_root": canary_root,
                    "repo_root": default_repo_root(),
                    "source_review_status": "pass",
                    "skip_static_contract": True,
                    "run_managed_live_interrupt": True,
                }
            )

        canary_artifact, canary_error, stop, mcp_bootstrap = codex_helm_interrupt.run_isolated_codex_operation(
            binary,
            engine=engine,
            package_root=strict_values[codex_helm_interrupt.PACKAGE_ROOT_ENV],
            api_url=strict_values[codex_helm_interrupt.API_URL_ENV],
            agents_token=strict_values[codex_helm_interrupt.AGENTS_TOKEN_ENV],
            provider_token=strict_values[codex_helm_interrupt.PROVIDER_TOKEN_ENV],
            output_root=canary_evidence_root,
            operation=_operation,
        )
        canary_artifact = canary_artifact or {}
        if not canary_artifact_path.is_file():
            package.write_json("raw/codex-provider-release-canary.json", canary_artifact)
        package.write_json("raw/codex-provider-release-canary-inline.json", canary_artifact)

        strict_outcomes = codex_helm_interrupt.codex_helm_interrupt_oracle(
            canary_artifact.get("canaries", {}).get("managed_live_interrupt") or {},
            stop,
            canary_error=canary_error,
        )

        operation_evidence = self._operation_evidence_map(canary_artifact.get("operation_evidence"))
        raw_events = codex_interrupt_cancel_raw_events(canary_artifact)
        provider_session_id = _first_codex_thread_id(canary_artifact) or self._session_id(package)
        projection, operation_evidence, projection_check = self._project_and_merge(
            package,
            operation_evidence=operation_evidence,
            raw_events=raw_events,
            provider_session_id=provider_session_id,
        )

        verdict = str(canary_artifact.get("verdict") or "red")
        interrupt_status = str((operation_evidence.get("interrupt") or {}).get("status") or STATUS_FAIL)
        projection_status = str(projection_check.get("status") or STATUS_FAIL)
        passed = verdict == "green" and interrupt_status == STATUS_PASS and projection_status == STATUS_PASS
        payload = {
            **projection,
            "status": STATUS_PASS if passed else STATUS_FAIL,
            "scenario": "interrupt_cancel",
            "provider_version": canary_artifact.get("codex_version") or canary_artifact.get("provider_version"),
            "codex_canary_artifact_path": str(canary_artifact_path),
            "codex_canary_evidence_root": str(canary_evidence_root),
            "codex_canary_verdict": verdict,
            "source_artifact_kind": canary_artifact.get("artifact_kind"),
            "synthetic": False,
            "operation_evidence": operation_evidence,
            "canonical_projection": self._projection_check_block(projection_check),
            "engine_identity": engine_identity,
            "package_identity": package_identity,
            "strict_oracle": {key: value.value for key, value in strict_outcomes.items()},
            "mcp_bootstrap": mcp_bootstrap,
        }
        if verdict != "green" or interrupt_status != STATUS_PASS:
            payload["failure_code"] = canary_artifact.get("failure_code") or "codex_interrupt_cancel_failed"
            payload["message"] = "Codex managed live interrupt canary did not pass."
        elif projection_status != STATUS_PASS:
            payload["failure_code"] = projection_check.get("failure_code") or "interrupt_cancel_projection_check_failed"
            payload["message"] = "Codex interrupt evidence did not pass canonical provider projection assertions."
        package.write_json("assertions/interrupt_cancel.json", payload)
        return payload

    def tool_call_result(self, package: EvidencePackage) -> dict[str, Any]:
        binary, binary_error = self._require_binary(package, "tool_call_result")
        if binary_error is not None:
            return binary_error

        from zerg.qa.codex_provider_release_canary import run_codex_provider_release_canary

        canary_evidence_root = package.path("raw", "codex-real-tool-canary-evidence")
        canary_artifact_path = package.path("raw", "codex-provider-release-canary.json")
        canary_artifact = run_codex_provider_release_canary(
            {
                "codex_bin": str(binary),
                "artifact": canary_artifact_path,
                "evidence_root": canary_evidence_root,
                "repo_root": default_repo_root(),
                "source_review_status": "pass",
                "skip_static_contract": True,
                "run_real_tool": True,
            }
        )
        if not canary_artifact_path.is_file():
            package.write_json("raw/codex-provider-release-canary.json", canary_artifact)
        package.write_json("raw/codex-provider-release-canary-inline.json", canary_artifact)

        operation_evidence = codex_tool_call_result_operation_evidence(canary_artifact)
        raw_events = codex_tool_call_result_raw_events(canary_artifact)
        provider_session_id = _first_codex_thread_id(canary_artifact) or self._session_id(package)
        projection, operation_evidence, projection_check = self._project_and_merge(
            package,
            operation_evidence=operation_evidence,
            raw_events=raw_events,
            provider_session_id=provider_session_id,
        )

        verdict = str(canary_artifact.get("verdict") or "red")
        tool_status = str((operation_evidence.get("tool_call_result") or {}).get("status") or STATUS_FAIL)
        projection_status = str(projection_check.get("status") or STATUS_FAIL)
        passed = verdict == "green" and tool_status == STATUS_PASS and projection_status == STATUS_PASS
        payload = {
            **projection,
            "status": STATUS_PASS if passed else STATUS_FAIL,
            "scenario": "tool_call_result",
            "provider_version": canary_artifact.get("codex_version") or canary_artifact.get("provider_version"),
            "codex_canary_artifact_path": str(canary_artifact_path),
            "codex_canary_evidence_root": str(canary_evidence_root),
            "codex_canary_verdict": verdict,
            "source_artifact_kind": canary_artifact.get("artifact_kind"),
            "synthetic": False,
            "operation_evidence": operation_evidence,
            "canonical_projection": self._projection_check_block(projection_check),
        }
        if verdict != "green" or tool_status != STATUS_PASS:
            payload["failure_code"] = canary_artifact.get("failure_code") or "codex_tool_call_result_failed"
            payload["message"] = "Codex real-tool call/result canary did not pass."
        elif projection_status != STATUS_PASS:
            payload["failure_code"] = projection_check.get("failure_code") or "tool_call_result_projection_check_failed"
            payload["message"] = "Codex real-tool call/result evidence did not pass canonical provider projection assertions."
        package.write_json("assertions/tool_call_result.json", payload)
        return payload

    def live_token_streaming(self, package: EvidencePackage) -> dict[str, Any]:
        binary, binary_error = self._require_binary(package, "live_token_streaming")
        if binary_error is not None:
            return binary_error

        from zerg.qa.codex_provider_release_canary import run_codex_provider_release_canary

        canary_evidence_root = package.path("raw", "codex-live-token-canary-evidence")
        canary_artifact_path = package.path("raw", "codex-provider-release-canary.json")
        canary_artifact = run_codex_provider_release_canary(
            {
                "codex_bin": str(binary),
                "artifact": canary_artifact_path,
                "evidence_root": canary_evidence_root,
                "repo_root": default_repo_root(),
                "source_review_status": "pass",
                "skip_static_contract": True,
                "run_managed_live_send": True,
            }
        )
        if not canary_artifact_path.is_file():
            package.write_json("raw/codex-provider-release-canary.json", canary_artifact)
        package.write_json("raw/codex-provider-release-canary-inline.json", canary_artifact)
        credentials_gap = _codex_canary_credentials_gap(canary_artifact, ("managed_live_send",))
        if credentials_gap:
            payload = {
                "status": STATUS_UNSUPPORTED_GAP,
                "scenario": "live_token_streaming",
                "failure_code": "codex_managed_bridge_credentials_missing",
                "message": "Codex live_token_streaming requires Runtime Host credentials.",
                "missing": credentials_gap,
                "codex_canary_artifact_path": str(canary_artifact_path),
                "codex_canary_evidence_root": str(canary_evidence_root),
                "source_artifact_kind": canary_artifact.get("artifact_kind"),
                "synthetic": False,
                "operation_evidence": {
                    "send_input": {
                        "status": STATUS_UNSUPPORTED_GAP,
                        "level": "live_token_required",
                        "canary": "managed_live_send",
                        "failure_code": "codex_managed_bridge_credentials_missing",
                    },
                    "live_token_behavior": {
                        "status": STATUS_UNSUPPORTED_GAP,
                        "level": "live_token_required",
                        "canary": "managed_live_send",
                        "failure_code": "codex_managed_bridge_credentials_missing",
                    },
                },
            }
            package.write_json("assertions/live_token_streaming.json", payload)
            return payload

        operation_evidence = codex_live_token_streaming_operation_evidence(canary_artifact)
        raw_events = codex_live_token_streaming_raw_events(canary_artifact)
        provider_session_id = _first_codex_thread_id(canary_artifact) or self._session_id(package)
        projection, operation_evidence, projection_check = self._project_and_merge(
            package,
            operation_evidence=operation_evidence,
            raw_events=raw_events,
            provider_session_id=provider_session_id,
        )

        verdict = str(canary_artifact.get("verdict") or "red")
        live_status = str((operation_evidence.get("live_token_behavior") or {}).get("status") or STATUS_FAIL)
        send_status = str((operation_evidence.get("send_input") or {}).get("status") or STATUS_FAIL)
        projection_status = str(projection_check.get("status") or STATUS_FAIL)
        passed = all(
            (
                verdict == "green",
                live_status == STATUS_PASS,
                send_status == STATUS_PASS,
                projection_status == STATUS_PASS,
            )
        )
        payload = {
            **projection,
            "status": STATUS_PASS if passed else STATUS_FAIL,
            "scenario": "live_token_streaming",
            "provider_version": canary_artifact.get("codex_version") or canary_artifact.get("provider_version"),
            "codex_canary_artifact_path": str(canary_artifact_path),
            "codex_canary_evidence_root": str(canary_evidence_root),
            "codex_canary_verdict": verdict,
            "source_artifact_kind": canary_artifact.get("artifact_kind"),
            "synthetic": False,
            "operation_evidence": operation_evidence,
            "canonical_projection": self._projection_check_block(projection_check),
        }
        if verdict != "green" or live_status != STATUS_PASS or send_status != STATUS_PASS:
            payload["failure_code"] = canary_artifact.get("failure_code") or "codex_live_token_streaming_failed"
            payload["message"] = "Codex managed live-send canary did not pass."
        elif projection_status != STATUS_PASS:
            payload["failure_code"] = projection_check.get("failure_code") or "live_token_streaming_projection_check_failed"
            payload["message"] = "Codex live-token evidence did not pass canonical provider projection assertions."
        package.write_json("assertions/live_token_streaming.json", payload)
        return payload

    def managed_session_e2e(self, package: EvidencePackage) -> dict[str, Any]:
        if not self.config.real_managed_session_e2e:
            payload = self._unsupported_payload(
                "managed_session_e2e",
                "managed_session_e2e_not_migrated",
                "No real no-token managed-session e2e adapter is implemented for this provider yet.",
            )
            package.write_json("assertions/managed_session_e2e.json", payload)
            return payload
        return self._run_codex_managed_session_canary_projection(
            package,
            scenario="managed_session_e2e",
            assertion_name="managed_session_e2e",
        )

    def resume_reattach(self, package: EvidencePackage) -> dict[str, Any]:
        return self._run_codex_managed_session_canary_projection(
            package,
            scenario="resume_reattach",
            assertion_name="resume_reattach",
            require_operation="reattach",
        )

    def cold_resume(self, package: EvidencePackage) -> dict[str, Any]:
        payload = self._run_codex_managed_session_canary_projection(
            package,
            scenario="helm_cold_resume_native",
            assertion_name="helm_cold_resume_native",
            require_operation="resume",
        )
        if payload.get("status") == STATUS_UNSUPPORTED_GAP and payload.get("failure_code") == "codex_managed_bridge_credentials_missing":
            payload["failure_code"] = "codex_cold_resume_canary_missing"
            payload["message"] = "Codex cold Resume needs a managed-live canary with Runtime Host credentials."
            package.write_json("assertions/helm_cold_resume_native.json", payload)
        return payload

    def _run_codex_interrupt_dispatch_proof(
        self,
        package: EvidencePackage,
        *,
        credentials_gap: list[str],
        canary_artifact_path: Path,
        canary_evidence_root: Path,
        source_artifact_kind: object,
    ) -> dict[str, Any]:
        contract = contract_for_provider("codex")

        def engine_ack(_frame: Mapping[str, Any]) -> Mapping[str, Any]:
            return {"ok": True, "result": {"exit_code": 0, "stdout": "interrupted", "stderr": ""}}

        with served_control_session(
            provider="codex",
            workspace=package.path("workspace"),
            command_types=("session.interrupt",),
            responder=engine_ack,
        ) as served:
            activity_before = served.activity_state()
            response = served.post_interrupt()
            frames = [dict(frame) for frame in served.commands]
            lease_rows = served.lease_rows()
        try:
            response_body = response.json()
        except ValueError:
            response_body = {}
        request = frames[0] if frames else {}
        sent_payload = frame_without_grant(request)
        assertions = {
            "command_dispatched": len(frames) == 1,
            "command_type_matches": request.get("command_type") == "session.interrupt",
            # The frame names the provider and carries the lease grant; nothing else.
            "payload_empty": sent_payload == {"provider": "codex"} and grant_matches_lease(request, lease_rows),
            "provider_is_codex": sent_payload.get("provider") == "codex",
            "transport_is_codex_app_server": (
                contract is not None
                and contract.managed_transport is not None
                and contract.managed_transport.value == "codex_app_server"
                and {row[3] for row in lease_rows} == {contract.control_plane}
            ),
            "result_ok": response.status_code == 200 and response_body.get("interrupt_dispatched") is True,
            "exit_code_zero": response_body.get("exit_code") == 0 and response_body.get("error") is None,
        }
        passed = all(assertions.values())
        raw_path = package.write_json(
            "raw/codex-interrupt-dispatch.json",
            {
                "credentials_gap": credentials_gap,
                "codex_canary_artifact_path": str(canary_artifact_path),
                "codex_canary_evidence_root": str(canary_evidence_root),
                "activity_state_before": activity_before,
                "calls": frames,
                "result": {"http_status": response.status_code, "body": response_body},
                "assertions": assertions,
            },
        )
        operations = {
            "interrupt": {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "level": "hermetic",
                "canary": "codex_managed_local_interrupt_dispatch",
                "failure_code": None if passed else "codex_interrupt_dispatch_failed",
                "source": "POST /api/sessions/{id}/interrupt-live on a served Runtime Host",
            },
            "live_interrupt_canary": {
                "status": STATUS_BLOCKED,
                "level": "live_token_required",
                "canary": "managed_live_interrupt",
                "failure_code": "codex_managed_bridge_credentials_missing",
            },
        }
        payload = self._write_session_projection(
            package,
            raw_events=(
                {
                    "type": "system",
                    "role": "system",
                    "text": "Codex managed-local interrupt dispatch command completed.",
                    "provider_session_id": "codex-interrupt-transport-session",
                    "source_canary": "codex_managed_local_interrupt_dispatch",
                    "evidence_origin": "managed_local_control_transport_proof",
                },
            ),
            operations=operations,
            provider_session_id="codex-interrupt-transport-session",
        )
        payload.update(
            {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "scenario": "interrupt_cancel",
                "assertions": assertions,
                "raw_interrupt_dispatch_path": str(raw_path),
                "codex_canary_artifact_path": str(canary_artifact_path),
                "codex_canary_evidence_root": str(canary_evidence_root),
                "source_artifact_kind": source_artifact_kind,
                "missing_live_credentials": credentials_gap,
                "proof_scope": "codex_managed_local_interrupt_dispatch",
                "synthetic": False,
                "operation_evidence": operations,
                "next": "Promote with managed-live Codex interrupt canary when Runtime Host credentials are present.",
            }
        )
        if not passed:
            payload["failure_code"] = "codex_interrupt_dispatch_failed"
            payload["message"] = "Codex interrupt dispatch proof did not pass."
        package.write_json("assertions/interrupt_cancel.json", payload)
        return payload

    def _run_codex_managed_session_canary_projection(
        self,
        package: EvidencePackage,
        *,
        scenario: str,
        assertion_name: str,
        require_operation: str | None = None,
    ) -> dict[str, Any]:
        binary, source = self._resolve_binary()
        if binary is None:
            payload = {
                "status": STATUS_FAIL,
                "failure_code": "provider_binary_not_found",
                "message": f"codex binary was not found for {scenario}",
                "binary_source": source,
            }
            package.write_json(f"assertions/{assertion_name}.json", payload)
            return payload

        from zerg.qa.codex_provider_release_canary import run_codex_provider_release_canary

        canary_evidence_root = package.path("raw", "codex-release-canary-evidence")
        canary_artifact_path = package.path("raw", "codex-provider-release-canary.json")
        canary_artifact = run_codex_provider_release_canary(
            {
                "codex_bin": str(binary),
                "artifact": canary_artifact_path,
                "evidence_root": canary_evidence_root,
                "repo_root": default_repo_root(),
                "source_review_status": "pass",
                "run_managed_tui_attach": scenario != "helm_cold_resume_native",
                "run_managed_cold_resume": scenario == "helm_cold_resume_native",
            }
        )
        if not canary_artifact_path.is_file():
            package.write_json("raw/codex-provider-release-canary.json", canary_artifact)
        package.write_json("raw/codex-provider-release-canary-inline.json", canary_artifact)
        operation_evidence = self._operation_evidence_map(canary_artifact.get("operation_evidence"))
        raw_events = codex_provider_release_raw_events(canary_artifact)
        provider_session_id = _first_codex_thread_id(canary_artifact) or self._session_id(package)
        projection, operation_evidence, projection_check = self._project_and_merge(
            package,
            operation_evidence=operation_evidence,
            raw_events=raw_events,
            provider_session_id=provider_session_id,
        )

        verdict = str(canary_artifact.get("verdict") or "red")
        credentials_gap = _codex_managed_bridge_credentials_gap(canary_artifact)
        projection_status = str(projection_check.get("status") or STATUS_FAIL)
        payload = {
            **projection,
            "status": STATUS_PASS if verdict == "green" and projection_status == STATUS_PASS else STATUS_FAIL,
            "scenario": scenario,
            "provider_version": canary_artifact.get("provider_version"),
            "codex_canary_artifact_path": str(canary_artifact_path),
            "codex_canary_evidence_root": str(canary_evidence_root),
            "codex_canary_verdict": verdict,
            "source_artifact_kind": canary_artifact.get("artifact_kind"),
            "synthetic": False,
            "operation_evidence": operation_evidence,
            "canonical_projection": self._projection_check_block(projection_check),
        }
        if credentials_gap:
            if scenario == "resume_reattach":
                return self._run_codex_resume_attach_command_proof(
                    package,
                    credentials_gap=credentials_gap,
                    canary_artifact_path=canary_artifact_path,
                    canary_evidence_root=canary_evidence_root,
                    source_artifact_kind=canary_artifact.get("artifact_kind"),
                )
            payload["status"] = STATUS_UNSUPPORTED_GAP
            payload["failure_code"] = "codex_managed_bridge_credentials_missing"
            payload["message"] = f"Codex {scenario} requires Runtime Host credentials."
            payload["missing"] = credentials_gap
        elif verdict != "green":
            payload["failure_code"] = canary_artifact.get("failure_code") or "codex_provider_release_canary_failed"
            payload["message"] = "Codex provider release canary did not pass."
        elif projection_status != STATUS_PASS:
            payload["failure_code"] = projection_check.get("failure_code") or f"{scenario}_projection_check_failed"
            payload["message"] = "Codex canary evidence did not pass canonical provider projection assertions."
        if require_operation and not credentials_gap and verdict == "green" and projection_status == STATUS_PASS:
            operation_status = str((operation_evidence.get(require_operation) or {}).get("status") or STATUS_FAIL)
            if operation_status != STATUS_PASS:
                payload["status"] = STATUS_FAIL
                payload["failure_code"] = f"codex_{require_operation}_evidence_missing"
                payload["message"] = f"Codex canary did not produce passing {require_operation} evidence."
        package.write_json(f"assertions/{assertion_name}.json", payload)
        return payload

    def _run_codex_resume_attach_command_proof(
        self,
        package: EvidencePackage,
        *,
        credentials_gap: list[str],
        canary_artifact_path: Path,
        canary_evidence_root: Path,
        source_artifact_kind: object,
    ) -> dict[str, Any]:
        longhouse_session_id = "33333333-3333-4333-8333-333333333333"
        command = _build_codex_managed_local_attach_command(longhouse_session_id)
        assertions = {
            "command_built": command is not None,
            "uses_engine_bridge_attach": "codex-bridge attach" in str(command or ""),
            "uses_longhouse_session_id": f"--session-id {longhouse_session_id}" in str(command or ""),
            "requires_longhouse_engine": "command -v longhouse-engine" in str(command or ""),
            "requires_codex": "command -v codex" in str(command or ""),
            "execs_engine": 'exec "$engine" codex-bridge attach' in str(command or ""),
            "uses_zsh_shell": str(command or "").startswith("zsh -lc "),
        }
        passed = all(assertions.values())
        raw_path = package.write_json(
            "raw/codex-reattach-command.json",
            {
                "command": command,
                "longhouse_session_id": longhouse_session_id,
                "credentials_gap": credentials_gap,
                "codex_canary_artifact_path": str(canary_artifact_path),
                "codex_canary_evidence_root": str(canary_evidence_root),
                "assertions": assertions,
            },
        )
        operations = {
            "reattach": {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "level": "hermetic",
                "canary": "codex_managed_local_attach_command_shape",
                "failure_code": None if passed else "codex_reattach_command_shape_failed",
                "source": "codex_managed_local_attach_command_contract",
            },
            "live_reattach_canary": {
                "status": STATUS_BLOCKED,
                "level": "live_no_token",
                "canary": "managed_tui_attach",
                "failure_code": "codex_managed_bridge_credentials_missing",
            },
        }
        payload = self._write_session_projection(
            package,
            raw_events=(
                {
                    "type": "system",
                    "role": "system",
                    "text": "Codex managed-local reattach command shape was built.",
                    "provider_session_id": longhouse_session_id,
                    "source_canary": "codex_managed_local_attach_command_shape",
                    "evidence_origin": "managed_local_transport_command_shape",
                },
            ),
            operations=operations,
            provider_session_id=longhouse_session_id,
        )
        payload.update(
            {
                "status": STATUS_PASS if passed else STATUS_FAIL,
                "scenario": "resume_reattach",
                "assertions": assertions,
                "raw_reattach_command_path": str(raw_path),
                "codex_canary_artifact_path": str(canary_artifact_path),
                "codex_canary_evidence_root": str(canary_evidence_root),
                "source_artifact_kind": source_artifact_kind,
                "missing_live_credentials": credentials_gap,
                "proof_scope": "codex_managed_local_attach_command_shape",
                "synthetic": False,
                "operation_evidence": operations,
                "next": "Promote with managed Codex process restart and same-thread reattach proof.",
            }
        )
        if not passed:
            payload["failure_code"] = "codex_reattach_command_shape_failed"
            payload["message"] = "Codex reattach command shape proof did not pass."
        package.write_json("assertions/resume_reattach.json", payload)
        return payload
