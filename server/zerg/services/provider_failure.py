"""What kind of provider-side failure stopped a turn, and how to say it.

A provider CLI fails for reasons that are not Longhouse's: its key or sign-in
was rejected, its API account is out of credits or its subscription has hit its
usage limit, it was rate limited, its model does not exist, its
vendor is down, the network dropped, or the CLI itself crashed. On 2026-12-08 a
Codex Console turn whose OpenAI key had no credits showed "Done" with no reply and
no error. Every place that tells a person about such a turn (the served headline,
the timeline row, the receipt of the message that started it) classifies the
provider's own words here, so they agree, and always carries those words.

Classification reads the text the provider wrote (its error message, the vendor's
error code inside it, an HTTP status). It is deliberately conservative: text it
cannot place is ``other``, which still shows as a failure with the provider's
words, never as success.
"""

from __future__ import annotations

import re

from zerg.generated.provider_brands import provider_display_name

PROVIDER_FAILURE_CLASSES = ("auth", "quota", "rate_limit", "model", "server", "network", "crash", "other")

# The code each class is recorded under (a run's end reason, a receipt's error
# code). Authentication keeps the codes the sign-in flow already reads.
FAILURE_CODES = {
    "auth": "provider_auth_invalid",
    "quota": "provider_quota_exceeded",
    "rate_limit": "provider_rate_limited",
    "model": "provider_model_unavailable",
    "server": "provider_unavailable",
    "network": "provider_unreachable",
    "crash": "provider_crashed",
    "other": "provider_error",
}
CODE_CLASSES = {code: cls for cls, code in FAILURE_CODES.items()} | {
    "provider_auth_required": "auth",
    "provider_auth_missing": "auth",
    "provider_auth_helper_failed": "auth",
}

# Ordered: the first class whose pattern matches wins. Quota before rate limit
# (OpenAI answers both with 429; `insufficient_quota` is the difference), and
# both before a bare status code.
_PATTERNS: tuple[tuple[str, re.Pattern[str]], ...] = (
    (
        "quota",
        re.compile(
            r"insufficient[_ ]quota|exceeded your current quota|credit balance|out of credits|billing|"
            r"usage[_ ]limit|quota[_ ]exceeded|resource[_ ]exhausted.*quota|payment required|\b402\b|"
            # A subscription (ChatGPT for Codex, Claude Pro or Max) out of its window: "You've hit your usage
            # limit. Upgrade to Pro ... or try again in 3 days", "5-hour limit reached · resets 3pm".
            r"hit your (usage )?limit|(session|weekly|daily|monthly|\d+-hour) limit|upgrade to (plus|pro|max|team)|"
            # Claude's StopFailure error types for a paused or unpaid account.
            r"billing_error|account_on_hold|account is on hold",
            re.IGNORECASE,
        ),
    ),
    (
        "auth",
        re.compile(
            r"invalid[_ ]api[_ ]key|incorrect api key|api key not valid|api_key_invalid|authentication|unauthori[sz]ed|"
            r"not logged in|please run /login|log ?in again|permission[_ ]denied|\b401\b|\b403\b|"
            # A subscription sign-in that lapsed: the stored token expired or was revoked.
            r"token (has )?expired|refresh[_ ]token|invalid[_ ]grant|sign(ed)? ?in again|signed out|logged out|"
            r"re-?authenticate|session expired|"
            # Claude's StopFailure error types for a rejected sign-in.
            r"authentication_failed|oauth_org_not_allowed|cloud_credential_error",
            re.IGNORECASE,
        ),
    ),
    ("rate_limit", re.compile(r"rate[_ ]limit|too many requests|\b429\b|resource[_ ]exhausted", re.IGNORECASE)),
    (
        "model",
        re.compile(
            r"model[_ ]not[_ ]found|model .{0,80}(does not exist|not found|not available|unavailable)|unknown model|"
            r"no such model|invalid model|not_found_error|\b404\b",
            re.IGNORECASE,
        ),
    ),
    (
        "server",
        re.compile(
            r"overloaded|server[_ ]error|internal (server )?error|service unavailable|bad gateway|gateway timeout|"
            r"\b5\d\d\b|unavailable",
            re.IGNORECASE,
        ),
    ),
    (
        "network",
        re.compile(
            r"connection (refused|reset|closed|dropped|error|failed)|network|timed? ?out|dns|could not resolve|"
            r"stream disconnected|socket|econn|unreachable|eof",
            re.IGNORECASE,
        ),
    ),
    (
        "crash",
        re.compile(
            r"panic|segmentation fault|sigsegv|sigkill|killed|core dumped|exited unexpectedly|crash|"
            # What each Console adapter says when its provider's process dies mid-turn.
            r"exited unsuccessfully|exited before the turn ended|exited during the turn",
            re.IGNORECASE,
        ),
    ),
)


def classify_provider_failure(text: object, *, status_code: object = None) -> str:
    """The class of a provider-side failure from the provider's own words (and an HTTP status when known)."""

    haystack = " ".join(str(text or "").split())
    if isinstance(status_code, int) and not isinstance(status_code, bool):
        haystack = f"{haystack} {status_code}"
    for cls, pattern in _PATTERNS:
        if pattern.search(haystack):
            return cls
    return "other"


def failure_code(cls: str) -> str:
    return FAILURE_CODES.get(cls, FAILURE_CODES["other"])


def failure_class_of_code(code: object) -> str | None:
    return CODE_CLASSES.get(str(code or ""))


def failure_headline(cls: str) -> str:
    """The session's headline while this failure is the latest thing that happened."""

    return {
        "auth": "Sign-in needed",
        "quota": "Usage limit reached",
        "rate_limit": "Rate limited",
        "model": "Model unavailable",
        "server": "Provider unavailable",
        "network": "Provider unreachable",
        "crash": "Provider crashed",
    }.get(cls, "Provider error")


def failure_sentence(cls: str, *, provider: object = None, detail: object = None) -> str:
    """What happened and what to do, then the provider's own words."""

    agent = provider_display_name(provider, fallback="The agent") if provider else "The agent"
    head = {
        "auth": f"{agent} could not sign in to its model provider. Sign in again on the machine running this session, then send again.",
        "quota": (
            f"{agent}'s account is out of credits or has hit its usage limit. "
            "Add credits, wait for the limit to reset, or raise it with the provider, then send again."
        ),
        "rate_limit": f"{agent} was rate limited by its model provider. Wait a little, then send again.",
        "model": f"{agent} could not use the model this session asked for. Pick a model your account can use, then send again.",
        "server": f"{agent}'s model provider is having problems. Try again in a few minutes.",
        "network": f"{agent} could not reach its model provider. Check the network on the machine running this session, then send again.",
        "crash": f"{agent} stopped unexpectedly. Send again to start it again.",
    }.get(cls, f"{agent} stopped with an error before it replied. Send again; if it keeps failing, check the session on its machine.")
    words = provider_words(detail)
    return f"{head} {agent} said: {words}" if words else head


def provider_words(detail: object, *, limit: int = 400) -> str:
    """The provider's message, on one line, without the wrapper text Longhouse adds around it."""

    text = " ".join(str(detail or "").split())
    for prefix in ("run_failed:", "API error:"):
        if text.lower().startswith(prefix.lower()):
            text = text[len(prefix) :].strip()
    text = re.sub(r"^Codex turn ended with status \w+:\s*", "", text)
    if len(text) > limit:
        text = text[: limit - 1].rstrip() + "…"
    return text
