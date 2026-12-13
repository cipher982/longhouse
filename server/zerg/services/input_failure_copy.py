"""What a person reads when a send or steer did not work.

A send or steer failure reaches the web and iOS composer as a receipt's
``last_error`` and as an HTTP error's ``message``. Before this module those
were whatever string the layer that failed wrote: an engine sentence with a run
id in it ("Codex Console turn 5677f350-... did not take the steer:
turn_not_steerable"), a catalog note, a bare code. This is the one place that
turns a failure into a sentence that says what happened and what to do. Clients
render it verbatim and keep using the code for their own logic.

Failure strings are written as ``"<code>: <detail>"`` (or a bare code) by the
code that knows the code; :func:`input_failure_code` recovers it, including from
the older shapes still stored on recent receipts.
"""

from __future__ import annotations

import re
from collections.abc import Mapping

from zerg.generated.provider_brands import provider_display_name
from zerg.services.provider_failure import classify_launch_failure
from zerg.services.provider_failure import failure_class_of_code
from zerg.services.provider_failure import failure_sentence

# HTTP status for a send or turn start whose outcome the server knows failed
# (the machine refused it, the provider did not launch) and for one whose
# outcome it does not know. Never 502 or 504: Cloudflare replaces any origin
# 502 or 504 with its own HTML page, so the typed body below never reached a
# browser and the web app re-sent a failed message as if the edge had dropped
# it. 424 and 503 pass through. Clients read the code, not the status.
INPUT_FAILED_STATUS = 424
INPUT_OUTCOME_UNKNOWN_STATUS = 503

_CODE = re.compile(r"^([a-z][a-z0-9_]{2,63})(?::\s*(.*))?$", re.DOTALL)
# An engine steer refusal: "<Provider> Console turn <run> did not take the steer: <reason>".
_ENGINE_STEER = re.compile(r"did not take the steer: ([a-z][a-z0-9_]+)\s*$")

# Codes that mean the same thing to the person sending.
_ALIASES = {
    "turn_not_steerable": "turn_ended",
    "steer_outcome_unknown": "delivery_unknown",
    "provider_unknown": "delivery_unknown",
    "provider_delivery_unknown": "delivery_unknown",
    "provider_auth_missing": "provider_auth_required",
    "provider_auth_invalid": "provider_auth_required",
    "provider_auth_helper_failed": "provider_auth_required",
    "idempotency_conflict": "input_conflict",
    "cancelled": "input_cancelled",
    "max_delivery_attempts": "delivery_expired",
    "attachment_rejected": "attachment_store_failed",
    "adapter_unavailable": "provider_unsupported",
    "machine_offline": "machine_unreachable",
    "device_offline": "machine_unreachable",
    "control_disconnected": "machine_unreachable",
    "steer_refused": "steer_failed",
    "dispatch_rejected": "steer_failed",
    "input_failed": "steer_failed",
}

# Stored strings from before failures carried a code, matched on their words.
_LEGACY_PHRASES = (
    ("expired before delivery", "delivery_expired"),
    ("interrupted", "delivery_interrupted"),
    ("recovery boundary", "delivery_unknown"),
    ("cancelled by user", "input_cancelled"),
    ("attachment store", "attachment_store_failed"),
    ("does not accept", "attachments_unsupported"),
)


# Failures that happened before the provider could read the message, so sending
# it again as a new message cannot duplicate it. A turn that failed after it
# started may already have taken the prompt, and a delivery-unknown send may
# still land, so neither is here. Canonical codes (after `_ALIASES`); clients
# read the served `retryable` flag and keep no list of their own.
_PRE_DELIVERY_CODES = frozenset(
    {
        "provider_auth_required",
        "provider_launch_failed",
        "provider_model_unavailable",
        "provider_not_found",
        "model_not_found",
        "cwd_not_found",
        "send_failed",
        "pi_native_send_failed",
        "omp_native_send_failed",
        "steer_failed",
        "steer_not_accepted",
    }
)


def input_failure_retryable(code: object) -> bool:
    """Whether a failed send with this code never reached the provider, so a fresh send is safe."""

    raw = str(code or "").strip().lower()
    return bool(raw) and _ALIASES.get(raw, raw) in _PRE_DELIVERY_CODES


def input_failure_code(raw: object) -> str | None:
    """The failure's code: its ``code:`` prefix, a bare code, or one recognised from older wording."""

    text = " ".join(str(raw or "").split())
    if not text:
        return None
    match = _CODE.match(text)
    code = match.group(1) if match else None
    if code is None:
        steer = _ENGINE_STEER.search(text)
        if steer:
            code = steer.group(1)
    if code is None:
        lowered = text.lower()
        code = next((code for phrase, code in _LEGACY_PHRASES if phrase in lowered), None)
    if code is None:
        return None
    return _ALIASES.get(code, code)


def input_failure_sentence(code: object, *, provider: object = None, detail: object = None) -> str:
    """One plain sentence for a send or steer that did not work: what happened, then what to do.

    A turn the provider itself failed (credits, rate limit, model, outage,
    network, crash) ends with the provider's own words from ``detail``.
    """

    failure_class = failure_class_of_code(code)
    if failure_class is not None and failure_class != "auth":
        return failure_sentence(failure_class, provider=provider, detail=detail)
    if str(code or "") == "run_failed":
        return failure_sentence("other", provider=provider, detail=detail)
    key = _ALIASES.get(str(code or ""), str(code or ""))
    if key == "provider_launch_failed" and detail:
        classified = classify_launch_failure(detail)
        if classified:
            return input_failure_sentence(classified, provider=provider, detail=detail)
    agent = provider_display_name(provider, fallback="The agent") if provider else "The agent"
    sentences = {
        "turn_ended": "The turn finished before your message arrived, so it was not added. Send it again to start a new turn.",
        "steer_requires_active_turn": "Nothing is running to steer right now. Send it again to start a new turn.",
        "delivery_unknown": (
            "Longhouse lost contact with the machine before it confirmed this message. "
            "It may still arrive, so check the conversation before sending it again."
        ),
        "input_receipt_unknown": "Longhouse could not confirm this message was saved. Send it again; it will not be sent twice.",
        "input_dispatch_in_flight": "This message is still being sent. Wait a moment before sending it again.",
        "delivery_interrupted": "Longhouse restarted while sending this message, so it was not delivered. Send it again.",
        "delivery_expired": "This message waited too long to be delivered and was dropped. Send it again if you still need it.",
        "runtime_draining": "Longhouse is restarting. Your message will send once it is back.",
        "machine_unreachable": "The machine running this session is offline, so the message was not sent. Send it again once it is back online.",
        "attachments_unsupported": f"{agent} cannot take images in this session. Remove the image and send again.",
        "attachment_store_failed": "Longhouse could not save the attached image. Attach it again and resend.",
        "input_queue_full": "Too many messages are already waiting for this session. Wait for the agent to catch up, then send again.",
        "input_cancelled": "This message was cancelled before it was sent.",
        "superseded_by_console_turn": "This queued message was cancelled because the conversation continued from Longhouse. Send it again if you still need it.",
        "input_conflict": "A different message was already sent with this one's ID. Send it again as a new message.",
        "input_already_rejected": "This message was already refused. Send it again as a new message.",
        "input_not_claimed": f"{agent} did not pick up this message in its terminal. Check that the session is still open on its machine, then send again.",
        "turn_active": f"{agent} was busy with another turn and did not take this message. Send it again when the turn ends.",
        "provider_auth_required": f"{agent} needs you to sign in again on the machine running this session. Sign in there, then send again.",
        "provider_unsupported": f"Longhouse cannot send messages to this {agent} session from here. Continue it in its terminal.",
        "provider_launch_failed": f"{agent} could not start on the machine running this session. Check that it is installed and signed in there, then send again.",
        "storage_ceiling": (
            "This workspace is out of storage, so the image was not saved. "
            "Send the message without it, or ask the operator to raise the limit."
        ),
        "too_many_attachments": "This message has more than 4 images attached. Remove some, then send again.",
        "unsupported_attachment_type": "This file type is unsupported. Attach a PNG, JPEG, GIF or WebP image instead.",
        "attachment_oversize": "An attached image exceeds the 2 MB limit. Attach a smaller image, then send again.",
        "empty_attachment": "An attached image was empty. Attach it again, then send.",
        "empty_attachments": "There was no image attached. Attach one, or send the message as text.",
        "attachment_signature_mismatch": "An attached file is not the image type it claims to be. Attach the image again, then send.",
        "session_unavailable": "This session cannot take messages right now. Reload it, then send again.",
        "report_id_unsupported": "A bug report can only be attached to a session Longhouse started. Send the message without it.",
        "invalid_intent": "Longhouse did not recognise how to send this message. Update the app, then send it again.",
        "input_rejected": "Longhouse refused this message. Check it and send it again.",
        "turn_start_timeout": f"{agent} did not start working on this message in time. Send it again; if it keeps happening, check the session on its machine.",
    }
    return sentences.get(
        key,
        f"{agent} did not take this message. Send it again; if it keeps failing, check the session on its machine.",
    )


def input_failure_message(raw: object, *, provider: object = None) -> str | None:
    """The sentence for a stored failure string, or None when there is no failure."""

    if not str(raw or "").strip():
        return None
    match = _CODE.match(" ".join(str(raw).split()))
    detail = match.group(2) if match else raw
    return input_failure_sentence(input_failure_code(raw), provider=provider, detail=detail)


# Readiness states the Machine Agent reports when a provider on that machine is
# signed out: its own probe says so (`not_authenticated`), or the last turn was
# refused for authentication (`auth_failed`, set by the engine from turn claims).
_SIGNED_OUT_READINESS = frozenset({"not_authenticated", "auth_failed"})


def provider_sign_in_notice(readiness: object, *, provider: object, machine_name: object) -> str | None:
    """A warning to show before sending, when the machine says its provider is signed out.

    Advice, not a gate: readiness is the machine's last report and can be stale,
    so clients warn and still let the message go.
    """

    if not isinstance(readiness, Mapping) or readiness.get("state") not in _SIGNED_OUT_READINESS:
        return None
    agent = provider_display_name(provider, fallback="The agent") if provider else "The agent"
    machine = str(machine_name or "").strip() or "its machine"
    if readiness.get("auth_failure_reason") == "provider_auth_helper_failed":
        return f"{agent}'s credential helper failed on {machine}. Fix it there, or messages will not reach {agent}."
    return f"{agent} on {machine} needs you to sign in again. Sign in there, or messages will not reach {agent}."
