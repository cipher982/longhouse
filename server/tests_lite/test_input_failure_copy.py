"""Every send or steer failure a person sees is one plain sentence, never engine text."""

from __future__ import annotations

import re

import pytest

from zerg.generated.provider_brands import MANAGED_PROVIDER_IDS
from zerg.generated.provider_brands import provider_display_name
from zerg.services.input_failure_copy import input_failure_code
from zerg.services.input_failure_copy import input_failure_message
from zerg.services.input_failure_copy import input_failure_sentence

RAW_MARKERS = re.compile(r"[a-z]+_[a-z_]+|[0-9a-f]{8}-[0-9a-f]{4}|Console turn|client_request_id")


@pytest.mark.parametrize(
    ("raw", "code"),
    [
        # The 2026-12-08 hosted stranger run, as stored before failures carried a code.
        ("Codex Console turn 5677f350-189a-47a0-958b-0a876b817d9d did not take the steer: turn_not_steerable", "turn_ended"),
        ("turn_ended", "turn_ended"),
        ("turn_ended: The active turn already ended.", "turn_ended"),
        ("delivery_unknown: control channel closed", "delivery_unknown"),
        ("steer_outcome_unknown", "delivery_unknown"),
        ("session input expired before delivery", "delivery_expired"),
        ("steer interrupted by restart", "delivery_interrupted"),
        ("provider_auth_invalid: Codex rejected its key", "provider_auth_required"),
        ("cancelled: cancelled by user", "input_cancelled"),
        ("Something nobody classified", None),
        ("", None),
        (None, None),
    ],
)
def test_failure_code_is_recovered_from_every_stored_shape(raw, code):
    assert input_failure_code(raw) == code


@pytest.mark.parametrize(
    "code",
    [
        "turn_ended",
        "turn_not_steerable",
        "steer_requires_active_turn",
        "delivery_unknown",
        "input_receipt_unknown",
        "input_dispatch_in_flight",
        "delivery_interrupted",
        "delivery_expired",
        "runtime_draining",
        "machine_offline",
        "attachments_unsupported",
        "attachment_store_failed",
        "input_queue_full",
        "input_cancelled",
        "superseded_by_console_turn",
        "input_conflict",
        "input_already_rejected",
        "input_not_claimed",
        "turn_active",
        "provider_auth_required",
        "provider_unsupported",
        "provider_launch_failed",
        "turn_start_timeout",
        "report_id_unsupported",
        "invalid_intent",
        "too_many_attachments",
        "unsupported_attachment_type",
        "attachment_oversize",
        "empty_attachment",
        "attachment_signature_mismatch",
        "session_unavailable",
        "input_rejected",
        "steer_failed",
        "never_seen_before",
        None,
    ],
)
@pytest.mark.parametrize("provider", [*MANAGED_PROVIDER_IDS, None])
def test_every_sentence_is_plain_and_says_what_to_do(code, provider):
    sentence = input_failure_sentence(code, provider=provider)
    assert not RAW_MARKERS.search(sentence), sentence
    assert "—" not in sentence  # no em dashes in user-facing text
    # What happened, then what to do: at least two sentences, or one that already says it.
    assert sentence.endswith("."), sentence
    assert sentence[0].isupper()


def test_the_stranger_run_steer_reads_as_a_plain_sentence():
    raw = "Codex Console turn 5677f350-189a-47a0-958b-0a876b817d9d did not take the steer: turn_not_steerable"
    assert input_failure_message(raw, provider="codex") == (
        "The turn finished before your message arrived, so it was not added. Send it again to start a new turn."
    )
    assert input_failure_message("   ") is None


def test_provider_name_is_the_brand():
    for provider in MANAGED_PROVIDER_IDS:
        label = provider_display_name(provider)
        assert input_failure_sentence("attachments_unsupported", provider=provider).startswith(f"{label} cannot take images")


def test_attachment_limits_match_the_server_limits():
    from zerg.services.session_input_attachments import MAX_ATTACHMENT_BYTES
    from zerg.services.session_input_attachments import MAX_ATTACHMENTS_PER_INPUT

    assert f"{MAX_ATTACHMENT_BYTES // 1024 // 1024} MB" in input_failure_sentence("attachment_oversize")
    assert f"more than {MAX_ATTACHMENTS_PER_INPUT} images" in input_failure_sentence("too_many_attachments")


def test_provider_launch_failed_reclassifies_model_not_found_and_preserves_provider_words():
    raw = 'provider_launch_failed: waiting for OMP to become ready: Model "global.openai.gpt-6.3-astra" not found'
    sentence = input_failure_message(raw, provider="omp")
    assert sentence == (
        "OMP could not use the model this session asked for. Pick a model your account can use, then send again. "
        'OMP said: Model "global.openai.gpt-6.3-astra" not found'
    )
    # A generic launch error with no known provider failure class keeps the install/sign-in guidance.
    generic = input_failure_message("provider_launch_failed: spawn failed", provider="omp")
    assert (
        generic
        == "OMP could not start on the machine running this session. Check that it is installed and signed in there, then send again."
    )


@pytest.mark.parametrize(
    ("code", "retryable"),
    [
        # Refused before the provider read the message: a fresh send cannot duplicate it.
        ("provider_auth_required", True),
        ("provider_auth_missing", True),
        ("provider_auth_invalid", True),
        ("provider_auth_helper_failed", True),
        ("provider_launch_failed", True),
        ("model_not_found", True),
        ("cwd_not_found", True),
        ("send_failed", True),
        ("steer_refused", True),
        ("steer_not_accepted", True),
        ("PROVIDER_AUTH_REQUIRED", True),
        # The provider may have it already, or it may still land.
        ("run_failed", False),
        ("delivery_unknown", False),
        ("steer_outcome_unknown", False),
        ("turn_start_timeout", False),
        ("", False),
        (None, False),
    ],
)
def test_retryable_is_decided_once_on_the_server(code, retryable):
    from zerg.services.input_failure_copy import input_failure_retryable

    assert input_failure_retryable(code) is retryable
