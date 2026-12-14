"""A provider-side failure is classified from the provider's own words, the same way everywhere."""

from __future__ import annotations

import pytest

from zerg.generated.provider_brands import MANAGED_PROVIDER_IDS
from zerg.qa.scripted_model_server import PROVIDER_ERRORS
from zerg.qa.scripted_model_server import provider_error_response
from zerg.qa.terminal_truth_provider_error import MESSAGES
from zerg.services.provider_failure import classify_provider_failure
from zerg.services.provider_failure import failure_class_of_code
from zerg.services.provider_failure import failure_code
from zerg.services.provider_failure import failure_headline
from zerg.services.provider_failure import failure_sentence


@pytest.mark.parametrize(
    ("text", "cls"),
    [
        # 2026-12-08 hosted stranger run: Codex with an OpenAI key that had no credits.
        ("Codex turn ended with status failed: Quota exceeded. Check your plan and billing details.", "quota"),
        ("stream error: insufficient_quota: You exceeded your current quota", "quota"),
        ("Your credit balance is too low to access the Anthropic API.", "quota"),
        ("API Error: 401 Invalid API key", "auth"),
        ("Not logged in - Please run /login", "auth"),
        ("API key not valid. Please pass a valid API key.", "auth"),
        ("Rate limit reached for requests", "rate_limit"),
        ("429 Too Many Requests", "rate_limit"),
        ("The model `gpt-9` does not exist or you do not have access to it.", "model"),
        ("Overloaded", "server"),
        ("500 Internal Server Error", "server"),
        ("stream disconnected before completion: connection reset", "network"),
        ("thread 'main' panicked at core/src/lib.rs", "crash"),
        # Console adapters, when their provider's process dies mid-turn (2026-12-08 crash cells).
        ("OMP process exited unexpectedly (signal: 9 (SIGKILL))", "crash"),
        ("Claude process exited unexpectedly (signal: 9 (SIGKILL))", "crash"),
        ("Pi process exited unsuccessfully", "crash"),
        ("agy exited before the turn ended", "crash"),
        ("OpenCode server exited during the turn (signal: 9 (SIGKILL))", "crash"),
        # Subscriptions: ChatGPT for Codex and Claude Pro or Max, out of their window or signed out.
        ("You've hit your usage limit. Upgrade to Pro (https://chatgpt.com/explore/pro) or try again in 3 days 2 hours.", "quota"),
        ("usage_limit_exceeded", "quota"),
        ("Claude AI usage limit reached|1796700000", "quota"),
        ("5-hour limit reached ∙ resets 3pm", "quota"),
        ("You've hit your limit · resets 7pm (UTC)", "quota"),
        ("Weekly limit reached", "quota"),
        ("Your access token could not be refreshed because your refresh token has expired. Please log out and sign in again.", "auth"),
        ("OAuth token has expired. Please obtain a new token or refresh your existing token.", "auth"),
        ("Rate limit reached for gpt-5 in organization org-x", "rate_limit"),
        # 2026-12-09 cinder: the Mac idle-slept mid-reply. Claude calls it a server_error; it was not the provider.
        ("API Error: Your computer went to sleep mid-response. The response above may be incomplete. server_error", "machine_slept"),
        ("something nobody has seen", "other"),
        ("", "other"),
    ],
)
def test_the_provider_words_name_the_class(text, cls):
    assert classify_provider_failure(text) == cls


@pytest.mark.parametrize("error", [e for e in PROVIDER_ERRORS if e != "network"])
@pytest.mark.parametrize("flavor", ["openai", "anthropic", "gemini"])
def test_every_scripted_vendor_failure_is_classified_as_itself(error, flavor):
    """The failure cells' scripted answers are the shapes the classifier must recognise in the field."""

    status, body, _headers = provider_error_response(flavor, error, MESSAGES[error])
    expected = {"model": "model", "server": "server"}.get(error, error)
    assert classify_provider_failure(str(body), status_code=status) == expected


def test_codes_round_trip_and_auth_keeps_the_sign_in_codes():
    for cls in ("machine_slept", "quota", "rate_limit", "model", "server", "network", "crash", "other"):
        assert failure_class_of_code(failure_code(cls)) == cls
    assert failure_class_of_code("provider_auth_required") == "auth"
    assert failure_class_of_code("run_failed") is None


@pytest.mark.parametrize("cls", ["machine_slept", "auth", "quota", "rate_limit", "model", "server", "network", "crash", "other"])
@pytest.mark.parametrize("provider", [*MANAGED_PROVIDER_IDS, None])
def test_sentences_say_what_happened_what_to_do_and_carry_the_provider_words(cls, provider):
    sentence = failure_sentence(cls, provider=provider, detail="run_failed: TTERRMSG1 out of luck")
    assert sentence.endswith("TTERRMSG1 out of luck")
    assert "run_failed" not in sentence
    assert "—" not in sentence
    assert failure_headline(cls)


def test_a_receipt_for_a_turn_the_provider_failed_says_so_in_the_providers_words():
    from zerg.services.console_turn_failures import console_terminal_failure
    from zerg.services.input_failure_copy import input_failure_message

    code, message = console_terminal_failure(
        "run_failed",
        "run_failed",
        "Codex turn ended with status failed: You exceeded your current quota, please check your plan and billing details.",
        "codex",
    )
    assert code == "provider_quota_exceeded"
    sentence = input_failure_message(f"{code}: {message}", provider="codex")
    assert sentence.startswith("Codex's account is out of credits or has hit its usage limit.")
    assert sentence.endswith("Codex said: You exceeded your current quota, please check your plan and billing details.")

    # The run's own end reason wins over guessing from the words.
    code, _ = console_terminal_failure("run_failed", "provider_rate_limited", "something odd", "claude")
    assert code == "provider_rate_limited"

    # Words it cannot place still read as a failure, with those words.
    code, message = console_terminal_failure("run_failed", "run_failed", "the frobnicator exploded", "pi")
    assert code is None
    sentence = input_failure_message(f"run_failed: {message}", provider="pi")
    assert "stopped with an error before it replied" in sentence
    assert sentence.endswith("said: the frobnicator exploded")


def test_a_crash_cell_holds_the_reply_open_and_kills_only_the_provider(tmp_path):
    """error_crash: the model never answers in time, and the provider (not Longhouse) is killed mid-turn."""

    import subprocess

    from zerg.qa.terminal_truth_provider_error import CRASH_HOLD_S
    from zerg.qa.terminal_truth_provider_error import kill_provider
    from zerg.qa.terminal_truth_provider_error import plan_error_cell
    from zerg.qa.terminal_truth_verdicts import CellSpec

    plan = plan_error_cell(CellSpec(provider="codex", mode="console", scenario="error_crash"))
    failing = next(turn for turn in plan.turns if turn["id"] == plan.turn_id("fail"))
    assert failing["pace"]["initial_delay"] == CRASH_HOLD_S and "error" not in failing
    # Longhouse runs no Shadow provider, so it cannot tell a killed one from a closed terminal.
    assert plan_error_cell(CellSpec(provider="codex", mode="shadow", scenario="error_crash")).not_measured

    provider = subprocess.Popen(["sleep", "300"], cwd=tmp_path)
    elsewhere = subprocess.Popen(["sleep", "300"], cwd=tmp_path.parent)
    try:
        killed = kill_provider(tmp_path, exclude=[])
        assert [pid for pid, _command in killed] == [provider.pid]
        assert provider.wait(timeout=10) == -9
        assert elsewhere.poll() is None
    finally:
        for process in (provider, elsewhere):
            process.kill()
            process.wait()


def test_a_sleep_cut_off_is_described_once_with_the_machine_and_what_to_do():
    from zerg.services.provider_failure import describe_failure

    words = "API Error: Your computer went to sleep mid-response. The response above may be incomplete."
    description = describe_failure(f"{words} server_error", provider="claude", machine="cinder")
    assert description["failure_class"] == "machine_slept"
    assert description["code"] == "machine_slept"
    assert description["headline"] == "Cut off: cinder went to sleep"
    assert description["sentence"] == "Claude's reply was cut off because cinder went to sleep. Send continue to pick up where it left off."
    assert "Provider unavailable" not in str(description)
    # Without a machine name it still never blames the provider.
    assert describe_failure(words)["headline"] == "Cut off: the machine went to sleep"
    # A run end reason names the class even when the words do not.
    assert describe_failure("odd", code="provider_rate_limited")["failure_class"] == "rate_limit"


def test_launch_failure_with_model_not_found_classifies_and_strips_readiness_wrapper():
    from zerg.services.provider_failure import classify_launch_failure
    from zerg.services.provider_failure import provider_words

    raw = 'waiting for OMP to become ready: Model "global.openai.gpt-6.3-astra" not found'
    assert classify_launch_failure(raw) == "provider_model_unavailable"
    assert provider_words(raw) == 'Model "global.openai.gpt-6.3-astra" not found'
    # Generic spawn failures stay generic so they remain provider_launch_failed.
    assert classify_launch_failure("spawn failed: ENOENT") is None
    assert classify_launch_failure("process did not start") is None


def test_provider_words_unwraps_json_error_envelopes():
    from zerg.services.provider_failure import describe_failure
    from zerg.services.provider_failure import provider_words

    codex_400 = (
        "run_failed: Codex turn ended with status failed: "
        '{"type":"error","error":{"message":"Invalid response.create payload: Invalid value: \'user\'. '
        "Supported values are: 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', and 'max'.\","
        '"type":"invalid_request_error","param":null,"code":null},"status":400}'
    )
    expected = (
        "Invalid response.create payload: Invalid value: 'user'. "
        "Supported values are: 'none', 'minimal', 'low', 'medium', 'high', 'xhigh', and 'max'."
    )
    assert provider_words(codex_400) == expected
    described = describe_failure(codex_400, provider="codex")
    assert described["words"] == expected
    assert described["failure_class"] == "other"
    # Non-JSON error strings stay intact.
    assert provider_words("plain error text") == "plain error text"
    # Classification still inspects raw JSON fields like status/type even when unwrapped.
    quota_json = '{"type":"error","error":{"message":"Check your billing details.","type":"insufficient_quota"},"status":429}'
    described_quota = describe_failure(quota_json, provider="codex")
    assert described_quota["failure_class"] == "quota"
    assert described_quota["words"] == "Check your billing details."
