"""Pure helpers for the timeline headline (the frozen per-session title).

The timeline card wants one stable, human-readable headline per session — the
"what is this about" anchor the user builds muscle memory on. Three concerns live
here, all pure (no DB, no IO) so all clients can rely on identical output:

- ``sanitize_title``: clean first-message or summary text into a short
  candidate. A path-only candidate is retained as model input, not display text.
- ``sanitize_timeline_title``: clean a display candidate and reject a bare
  absolute path before it reaches a timeline.
- ``resolve_timeline_title``: the fallback ladder that always yields a non-empty
  headline, preferring the frozen ``anchor_title`` so the row stays stable as the
  live ``summary_title`` keeps drifting underneath.
"""

from __future__ import annotations

import re

# Heuristic word budget for a glanceable headline. ~8 words fits an iOS row.
_MAX_TITLE_WORDS = 8
_MAX_TITLE_CHARS = 80

# Noise we strip before extracting words. Order matters: fenced blocks and
# images go first so their contents never leak into the headline.
_CONTROL_CHARS_RE = re.compile(r"[\x00-\x08\x0b\x0c\x0e-\x1f\x7f]")
_FENCE_RE = re.compile(r"```.*?```", re.DOTALL)
# Any run of code-fence backticks (handles unterminated fences in mid-paste
# first messages, e.g. "```\nplease fix").
_LOOSE_FENCE_RE = re.compile(r"`{3,}[a-zA-Z0-9_-]*")
# Inline code is stripped entirely (not unwrapped): a backticked command or
# path is noise, not a headline.
_INLINE_CODE_RE = re.compile(r"`[^`]*`")
_TAG_RE = re.compile(r"</?[a-zA-Z][^>]*>")  # <thinking>, </system>, HTML tags
# Provider special-token markup: DeepSeek's fullwidth-bar tokens (e.g.
# <｜DSML｜tool_calls>, U+FF5C) and ASCII-pipe tokens other providers use
# (<|im_start|>, <|tool_calls|>). _TAG_RE never matches these -- the char
# after "<" is neither ASCII "<" text nor a-zA-Z -- so this markup survives
# as a title unless stripped separately.
_FULLWIDTH_TOKEN_RE = re.compile(r"<｜[^<>]*>")
_PIPE_TOKEN_RE = re.compile(r"<\|[^<>]*\|>")
_IMAGE_TAG_RE = re.compile(r"\[image[^\]]*\]", re.IGNORECASE)
_MD_IMAGE_RE = re.compile(r"!\[[^\]]*\]\([^)]*\)")
_MD_LINK_RE = re.compile(r"\[([^\]]+)\]\([^)]*\)")
_URL_RE = re.compile(r"https?://\S+|www\.\S+")
_ABSOLUTE_PATH_TITLE_RE = re.compile(r"^(?:/(?:Users|home|private|tmp|var)/[^\s]+|[A-Za-z]:[\\/][^\s]+)$")
_TRIPLE_QUOTE_RE = re.compile(r'"""|\'\'\'')
_LEADING_QUOTE_RUN_RE = re.compile(r"""(?m)^[ \t]*["']{2,}""")
_HEADING_PREFIX_RE = re.compile(r"^\s{0,3}#{1,6}\s+")
_WHITESPACE_RE = re.compile(r"\s+")

# Assurance/factory harness seed markers. The resume/provide-factory harness
# drives synthetic sessions whose first user message is a deterministic marker
# like LONGHOUSE_OPENCODE_RESUME_SEED_<hex>, not a real user request. AI-titling
# such a marker adds no information (the fallback title is the marker itself),
# so we skip LLM work for them. Matching on the well-formed "_RESUME_SEED_"
# token keeps this honest: content must carry the marker shape, never a loose
# prefix that could clip a real user's message.
RESUME_SEED_TOKEN = "_RESUME_SEED_"


def is_resume_seed_marker(text: str | None) -> bool:
    """True when first-user-message text is an automation seed marker.

    The provider resume/factory assurance harness enqueues synthetic sessions
    whose first message is a generated resume seed token (a formatted brand
    like LONGHOUSE_<provider>_RESUME_SEED_<hex>). These are not real user
    requests and never deserve an AI title: the deterministic fallback title is
    the marker itself. Returns True only for text containing the well-formed
    "_RESUME_SEED_" token so a normal prompt can never accidentally match.
    """
    return bool(text) and RESUME_SEED_TOKEN in str(text)


def sanitize_title(text: str | None, *, max_words: int = _MAX_TITLE_WORDS) -> str | None:
    """Return a short sanitized title candidate from arbitrary text, or None.

    A path-only candidate is preserved for title-model input eligibility;
    display callers must use ``sanitize_timeline_title`` to reject bare paths.
    Strips code fences, image tags, markdown links, and URLs, collapses
    whitespace, then keeps the first ``max_words`` words.
    """
    if not text:
        return None

    cleaned = _CONTROL_CHARS_RE.sub(" ", text)
    cleaned = _FENCE_RE.sub(" ", cleaned)
    cleaned = _LOOSE_FENCE_RE.sub(" ", cleaned)  # unterminated/leftover fences
    cleaned = _MD_IMAGE_RE.sub(" ", cleaned)
    cleaned = _IMAGE_TAG_RE.sub(" ", cleaned)
    cleaned = _MD_LINK_RE.sub(r"\1", cleaned)  # keep link label, drop target
    cleaned = _URL_RE.sub(" ", cleaned)
    cleaned = _INLINE_CODE_RE.sub(" ", cleaned)  # drop backticked code/paths
    cleaned = _TAG_RE.sub(" ", cleaned)  # <thinking>, html, tool tags
    cleaned = _FULLWIDTH_TOKEN_RE.sub(" ", cleaned)  # <｜DSML｜tool_calls>
    cleaned = _PIPE_TOKEN_RE.sub(" ", cleaned)  # <|im_start|>, <|tool_calls|>
    cleaned = _TRIPLE_QUOTE_RE.sub(" ", cleaned)
    cleaned = _LEADING_QUOTE_RUN_RE.sub(" ", cleaned)

    # Prefer a human line, but preserve path-only text for model-input callers.
    line = ""
    path_line: str | None = None
    for raw_line in cleaned.splitlines():
        candidate = _HEADING_PREFIX_RE.sub("", raw_line).strip()
        if not candidate or not any(ch.isalnum() for ch in candidate):
            continue
        if is_path_like_title(candidate):
            if path_line is None:
                path_line = candidate
            continue
        line = candidate
        break
    if not line:
        line = path_line or ""
    if not line:
        return None

    line = _WHITESPACE_RE.sub(" ", line).strip()
    if not line:
        return None

    words = line.split(" ")
    if len(words) > max_words:
        line = " ".join(words[:max_words]).rstrip(",.;:—-") + "…"

    if len(line) > _MAX_TITLE_CHARS:
        line = line[: _MAX_TITLE_CHARS - 1].rstrip() + "…"

    return line or None


def structured_fallback_title(project: str | None, git_branch: str | None = None) -> str:
    """Last-resort headline when there is no content to summarize."""
    parts = [p for p in (project, git_branch) if p and p.strip()]
    if parts:
        return " · ".join(p.strip() for p in parts)
    return "Untitled session"


def is_path_like_title(text: str | None) -> bool:
    """Return true for a raw absolute path, which is poor timeline copy."""

    stripped = str(text or "").strip()
    first_line = stripped.splitlines()[0] if stripped else ""
    return bool(_ABSOLUTE_PATH_TITLE_RE.fullmatch(first_line)) and ("/" in first_line or "\\" in first_line)


def sanitize_timeline_title(text: str | None, *, max_words: int = _MAX_TITLE_WORDS) -> str | None:
    """Clean a title candidate and reject a bare provider-local path.

    A path can be valid transcript content, but it is not a useful session
    headline. Keep that distinction at the title boundary so model output and
    display fallbacks cannot freeze or render a pasted filesystem path.
    """

    title = sanitize_title(text, max_words=max_words)
    return None if title and is_path_like_title(title) else title


def empty_session_title(project: str | None, provider: str | None) -> str:
    """Explicit headline when no titleable transcript or Console prompt exists.

    A session shell is created before the first turn is sent (Console) or before
    the provider writes a transcript (Helm). Those zero-content rows used to
    fall through to the bare project name and looked like failed AI titles.
    Emptiness is a projection of facts, not a stored type: all content counts
    are zero AND there is no usable prompt or anchor title; a missing preview
    alone is not enough, because projection can lag and some inputs are not
    text-titleable. An empty shell is not title debt and never calls the title
    model (title_state stays awaiting_input). Whether it shows in lists is
    decided server-side by the visibility policy, never by clients.
    """
    context = str(project or "").strip() or str(provider or "Session").strip().title()
    return f"{context} · Empty session"


def resolve_title_provenance(
    *,
    anchor_title: str | None,
    first_user_message: str | None,
    user_messages: int | None,
    title_retry_at: object | None,
    title_last_error: str | None = None,
    anchor_title_source: str | None = None,
    console_prompt: str | None = None,
) -> tuple[str, str]:
    """Return the API-visible title state and source.

    Display fallbacks remain useful, but they are intentionally distinguishable
    from an AI title so operational title debt cannot disappear in a readable
    timeline row. An accepted Console prompt is a fallback candidate, never a
    completed title.
    """
    # A bounded title failure may have left an old deterministic prompt in the
    # write-once anchor column. It is still useful transcript text, but it is
    # not an AI title and must not be reported as ready.
    if sanitize_timeline_title(anchor_title) and not str(title_last_error or "").strip():
        if anchor_title_source == "user":
            return "ready", "user"
        if anchor_title_source == "provider":
            return "ready", "provider"
        return "ready", "ai"
    prompt_title = sanitize_timeline_title(first_user_message) or sanitize_timeline_title(console_prompt)
    if (user_messages or 0) > 0 or prompt_title:
        return (
            "degraded" if title_retry_at is not None or str(title_last_error or "").strip() else "pending",
            "prompt" if prompt_title else "project",
        )
    return "awaiting_input", "project"


def resolve_timeline_title(
    *,
    anchor_title: str | None,
    first_user_message: str | None,
    project: str | None,
    git_branch: str | None = None,
    provider: str | None = None,
    user_messages: int | None = None,
    assistant_messages: int | None = None,
    tool_calls: int | None = None,
    console_prompt: str | None = None,
) -> str:
    """Resolve the stable headline a client should render. Always non-empty.

    Ladder (highest signal + most stable first):
      1. frozen ``anchor_title`` — the durable AI title, set once
      2. a sanitized ``first_user_message`` transcript prompt
      3. a sanitized accepted Console turn prompt while its transcript is pending
      4. an explicit empty-session headline when all content counts are zero
      5. structured ``{project} · {branch}`` context fallback
    Summary fields are deliberately not inputs. They are drifting search
    artifacts; allowing them here would make a summary race look like a
    successfully generated session title and hide title debt.
    """
    frozen = sanitize_timeline_title(anchor_title)
    if frozen:
        return frozen

    from_message = sanitize_timeline_title(first_user_message)
    if from_message:
        return from_message
    from_console_prompt = sanitize_timeline_title(console_prompt)
    if from_console_prompt:
        return from_console_prompt

    counts_are_known = user_messages is not None and assistant_messages is not None and tool_calls is not None
    if counts_are_known and not any((user_messages, assistant_messages, tool_calls)):
        return empty_session_title(project, provider)

    return structured_fallback_title(project, git_branch)


def freeze_anchor_title(summary_title: str | None) -> str | None:
    """Sanitized snapshot to persist as the frozen anchor, or None to skip.

    Called when a summary first becomes ready (write-once) or when a session
    closes (promotion). Never freezes garbage: if the title sanitizes to
    nothing, returns None and the row stays unfrozen until a better title
    arrives (or close-time promotion fills it in).
    """
    return sanitize_timeline_title(summary_title)
