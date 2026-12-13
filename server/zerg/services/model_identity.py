"""Canonical 4-tier model identity: harness -> upstream provider -> model -> reasoning effort.

One module owns model-string parsing, route visibility, clean display names,
per-harness reasoning ladders, and virtual grouping for harnesses whose
reasoning tier is encoded inside the model id (Cursor, Antigravity).
"""

from __future__ import annotations

import json
import re
from dataclasses import dataclass
from pathlib import Path
from typing import Any
from typing import Iterable
from typing import Mapping


def _load_model_capabilities() -> dict[str, Any]:
    """Load the canonical harness capabilities contract from config/model-capabilities.json."""
    here = Path(__file__).resolve()
    candidates: list[Path] = [
        here.parents[1] / "_config" / "model-capabilities.json",
        Path("/config/model-capabilities.json"),
        *(parent / "config" / "model-capabilities.json" for parent in here.parents),
    ]
    for candidate in candidates:
        if candidate.is_file():
            try:
                loaded = json.loads(candidate.read_text(encoding="utf-8"))
                if isinstance(loaded, dict) and isinstance(loaded.get("harnesses"), dict):
                    return loaded
            except (OSError, ValueError):
                continue
    # Fallback when packaged without the config file.
    return {
        "version": 1,
        "canonical_effort_order": ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra", "auto"],
        "harnesses": {
            "claude": {
                "multi_upstream": False,
                "effort_mode": "orthogonal",
                "efforts": ["low", "medium", "high", "xhigh", "max"],
                "default_effort": None,
                "default_route": "anthropic",
                "visible_non_default_routes": ["bedrock", "vertex"],
            },
            "codex": {
                "multi_upstream": False,
                "effort_mode": "orthogonal",
                "efforts": ["none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                "default_effort": None,
                "default_route": "openai",
            },
            "omp": {
                "multi_upstream": True,
                "effort_mode": "orthogonal",
                "efforts": ["off", "minimal", "low", "medium", "high", "xhigh", "max", "auto"],
                "default_effort": None,
            },
            "pi": {
                "multi_upstream": True,
                "effort_mode": "orthogonal",
                "efforts": ["off", "minimal", "low", "medium", "high", "xhigh", "max"],
                "default_effort": None,
            },
            "opencode": {
                "multi_upstream": True,
                "effort_mode": "per_model",
                "efforts": ["off", "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"],
                "default_effort": None,
            },
            "antigravity": {
                "multi_upstream": False,
                "effort_mode": "variant",
                "variant_efforts": ["low", "medium", "high", "xhigh"],
                "efforts": [],
                "default_effort": None,
            },
            "cursor": {
                "multi_upstream": False,
                "effort_mode": "variant",
                "variant_efforts": ["low", "medium", "high", "xhigh"],
                "efforts": [],
                "default_effort": None,
            },
        },
    }


MODEL_CAPABILITIES: dict[str, Any] = _load_model_capabilities()
_HARNESS_SPECS: dict[str, dict[str, Any]] = dict(MODEL_CAPABILITIES.get("harnesses") or {})

# Harnesses that route across multiple upstream LLM/billing providers
# (e.g. cursor, amazon-bedrock, google, openrouter). Here (upstream_provider, model)
# is the identity of a model and the route is always surfaced in UI.
MULTI_UPSTREAM_HARNESSES: frozenset[str] = frozenset(name for name, spec in _HARNESS_SPECS.items() if spec.get("multi_upstream") is True)

# Harnesses where effort is encoded in the model id rather than an orthogonal flag.
VARIANT_EFFORT_HARNESSES: frozenset[str] = frozenset(name for name, spec in _HARNESS_SPECS.items() if spec.get("effort_mode") == "variant")

# Per-harness suffix vocabulary for variant-encoded models. Intentionally narrow
# so distinct models like `gpt-5.1-codex-max` or `claude-4.5-sonnet-thinking`
# are never false-split into bogus effort tiers.
VARIANT_EFFORT_LEVELS_BY_HARNESS: dict[str, tuple[str, ...]] = {
    name: tuple(spec.get("variant_efforts") or ()) for name, spec in _HARNESS_SPECS.items() if spec.get("effort_mode") == "variant"
}

# Canonical ordering of reasoning effort tiers across all harnesses.
CANONICAL_EFFORT_ORDER: tuple[str, ...] = tuple(MODEL_CAPABILITIES.get("canonical_effort_order") or ())
_EFFORT_RANK: dict[str, int] = {level: idx for idx, level in enumerate(CANONICAL_EFFORT_ORDER)}
_KNOWN_EFFORTS: frozenset[str] = frozenset(CANONICAL_EFFORT_ORDER)

# Orthogonal Console effort levels per harness (used when a machine catalog does
# not supply per-model levels, and for server-side launch/turn validation).
HARNESS_EFFORT_LEVELS: dict[str, tuple[str, ...]] = {
    name: tuple(spec.get("efforts") or ())
    for name, spec in _HARNESS_SPECS.items()
    if spec.get("effort_mode") in {"orthogonal", "per_model"} and spec.get("efforts")
}

# All harnesses preserve their own CLI config default unless the user picks one.
HARNESS_DEFAULT_EFFORT: dict[str, str] = {
    name: str(spec["default_effort"])
    for name, spec in _HARNESS_SPECS.items()
    if isinstance(spec.get("default_effort"), str) and spec["default_effort"].strip()
}

# Harnesses whose effort control is opt-in per model (only models reporting
# configured variants/efforts expose an effort selector).
PER_MODEL_EFFORT_HARNESSES: frozenset[str] = frozenset(
    name for name, spec in _HARNESS_SPECS.items() if spec.get("effort_mode") == "per_model"
)

_ROUTE_ALIASES: dict[str, str] = {
    "amazon-bedrock": "bedrock",
    "aws-bedrock": "bedrock",
    "bedrock": "bedrock",
    "google-vertex": "vertex",
    "vertex-ai": "vertex",
    "vertex": "vertex",
    "google-gemini": "google",
    "google-ai-studio": "google",
    "google": "google",
    "gemini": "google",
    "openrouter": "openrouter",
    "opencode-go": "opencode-go",
    "cursor": "cursor",
    "anthropic": "anthropic",
    "openai": "openai",
    "groq": "groq",
    "xai": "xai",
    "ollama": "ollama",
    "github-copilot": "copilot",
}

_KNOWN_ROUTE_PREFIXES: frozenset[str] = frozenset(
    {
        *_ROUTE_ALIASES.keys(),
        "go",
        "zai",
        "z-ai",
        "mistral",
        "together",
        "fireworks",
        "azure",
        "azure-openai",
        "deepseek",
        "cohere",
        "perplexity",
    }
)

# AWS Bedrock cross-region or regional model prefixes (e.g.
# "global.openai.gpt-6.2-sol", "us.anthropic.claude-opus-5-5",
# "anthropic.claude-opus-5-5", "global.amazon.ergo-1.0").
_BEDROCK_PREFIX_RE = re.compile(
    r"^(?:(?:global|us|eu|ap|apac|ca|sa|me|af|gov|us-gov)\.)?"
    r"(?:openai|anthropic|amazon|meta|mistral|deepseek|cohere|ai21|qwen|google|writer|twelvelabs)\.",
    re.IGNORECASE,
)

# Google Vertex AI Claude version suffix (e.g. "claude-sonnet-4@20250514").
_VERTEX_MODEL_RE = re.compile(r"^claude-[a-z0-9._-]+@\d{8}$", re.IGNORECASE)

# Trailing parenthesized effort (e.g. Antigravity "Gemini 4 Neon (High)").
_PAREN_EFFORT_RE = re.compile(r"\s*\((off|none|minimal|low|medium|high|xhigh|max|ultra|auto)\)\s*$", re.IGNORECASE)

# Embedded hyphen effort suffix used by Antigravity / Cursor variant ids
# (e.g. "gemini-4-neon-high", "gpt-5.3-codex-low").
_VARIANT_SUFFIX_RE = re.compile(
    r"^(?P<base>.+?)-(?P<effort>low|medium|high|xhigh)$",
    re.IGNORECASE,
)


@dataclass(frozen=True)
class ParsedModelRef:
    """Normalized 4-tier view of a model reference."""

    wire_model: str
    base_model: str
    display_name: str
    upstream_provider: str | None
    display_route: str | None
    effort: str | None


def normalize_route_name(raw: str | None) -> str | None:
    """Canonicalize an upstream provider name for display and filtering."""
    text = (raw or "").strip().lower()
    if not text:
        return None
    return _ROUTE_ALIASES.get(text, text)


def sort_efforts(levels: Iterable[str]) -> list[str]:
    """Deduplicate and order reasoning levels on the canonical ladder."""
    seen: set[str] = set()
    cleaned: list[str] = []
    for raw in levels:
        level = (raw or "").strip().lower()
        if not level or level in seen:
            continue
        seen.add(level)
        cleaned.append(level)
    return sorted(cleaned, key=lambda item: (_EFFORT_RANK.get(item, len(CANONICAL_EFFORT_ORDER)), item))


def is_multi_upstream_harness(harness: str | None) -> bool:
    return (harness or "").strip().lower() in MULTI_UPSTREAM_HARNESSES


def visible_route_for_harness(harness: str | None, route: str | None) -> str | None:
    """Return the route badge to show in UI, suppressing noise on single-provider harnesses.

    - Multi-provider harnesses (omp, pi, opencode): always show the route when known.
    - Claude: show non-default routes (bedrock, vertex), never redundant anthropic.
    - Codex: show non-default routes (azure, ollama, openrouter, etc.), never redundant openai.
    - Single-provider harnesses (cursor, antigravity): omit route.
    """
    canonical = normalize_route_name(route)
    if not canonical:
        return None
    h = (harness or "").strip().lower()
    if h in MULTI_UPSTREAM_HARNESSES:
        return canonical
    spec = _HARNESS_SPECS.get(h) or {}
    visible_explicit = spec.get("visible_non_default_routes")
    if isinstance(visible_explicit, list):
        return canonical if canonical in visible_explicit else None
    default_route = spec.get("default_route")
    if isinstance(default_route, str) and default_route.strip():
        return None if canonical == normalize_route_name(default_route) else canonical
    return None


def _strip_colon_effort(raw: str) -> tuple[str, str | None]:
    if ":" not in raw:
        return raw, None
    prefix, suffix = raw.rsplit(":", 1)
    candidate = suffix.strip().lower()
    if candidate in _KNOWN_EFFORTS and prefix.strip():
        return prefix.strip(), candidate
    return raw, None


def _strip_paren_effort(raw: str) -> tuple[str, str | None]:
    match = _PAREN_EFFORT_RE.search(raw)
    if not match:
        return raw, None
    base = raw[: match.start()].strip()
    if not base:
        return raw, None
    return base, match.group(1).lower()


def split_variant_effort(raw: str, harness: str | None = None) -> tuple[str, str | None]:
    """Split a Cursor/Antigravity variant id like 'gemini-4-neon-high' -> ('gemini-4-neon', 'high')."""
    text = (raw or "").strip()
    match = _VARIANT_SUFFIX_RE.match(text)
    if not match:
        return text, None
    base = match.group("base").strip()
    effort = match.group("effort").lower()
    if not base:
        return text, None
    if harness is not None:
        allowed = VARIANT_EFFORT_LEVELS_BY_HARNESS.get(harness.strip().lower())
        if allowed is not None and effort not in allowed:
            return text, None
    return base, effort


def short_model_name(raw: str | None) -> str | None:
    """Return the raw model id verbatim, stripping only an inline effort suffix.

    We intentionally keep Bedrock prefixes ('global.openai.', 'us.anthropic.'),
    OpenRouter vendor prefixes ('deepseek/', 'z-ai/'), 'claude-', hyphens, and
    context tags ('[1m]') intact so no routing/profile information is hidden.
    """
    text = (raw or "").strip()
    if not text:
        return None
    text, _ = _strip_colon_effort(text)
    text, _ = _strip_paren_effort(text)
    return text.strip() or None


def parse_model_ref(
    harness: str | None,
    raw_model: str | None,
    *,
    raw_upstream: str | None = None,
    raw_effort: str | None = None,
) -> ParsedModelRef:
    """Parse raw model, upstream provider, and effort into one clean 4-tier structure."""
    h = (harness or "").strip().lower()
    raw = (raw_model or "").strip()

    stripped, colon_effort = _strip_colon_effort(raw)
    if h == "antigravity" or not h:
        stripped, paren_effort = _strip_paren_effort(stripped)
    else:
        paren_effort = None

    extracted_route: str | None = None
    model_without_route = stripped
    explicit_route = normalize_route_name(raw_upstream)
    if "/" in stripped:
        first, rest = stripped.split("/", 1)
        first_clean = first.strip().lstrip("~").lower()
        # When an explicit upstream route is already known (e.g. native_provider="openrouter"
        # for "deepseek/deepseek-v4"), only strip the leading segment if it matches that route.
        if rest.strip():
            if explicit_route:
                if normalize_route_name(first_clean) == explicit_route:
                    extracted_route = first_clean
                    model_without_route = rest.strip()
            elif h in MULTI_UPSTREAM_HARNESSES or first_clean in _KNOWN_ROUTE_PREFIXES:
                extracted_route = first_clean
                model_without_route = rest.strip()

    if _BEDROCK_PREFIX_RE.match(model_without_route) or model_without_route.lower().startswith("arn:aws:bedrock:"):
        extracted_route = extracted_route or "bedrock"
    elif _VERTEX_MODEL_RE.match(model_without_route):
        extracted_route = extracted_route or "vertex"

    upstream = explicit_route or normalize_route_name(extracted_route)
    display_route = visible_route_for_harness(h, upstream)

    explicit_effort = (raw_effort or "").strip().lower() or None
    variant_base = model_without_route
    variant_effort: str | None = None
    if h in VARIANT_EFFORT_HARNESSES and not explicit_effort and not colon_effort and not paren_effort:
        variant_base, variant_effort = split_variant_effort(model_without_route, h)

    effort = explicit_effort or colon_effort or paren_effort or variant_effort

    # Preserve the sendable wire model id verbatim (stripping only a redundant
    # :effort suffix on OMP/Pi when effort is carried separately). Only prepend
    # an explicit raw_upstream (e.g. "amazon-bedrock", "openrouter"), never an
    # inferred display alias like "bedrock".
    wire_model = stripped if h in MULTI_UPSTREAM_HARNESSES and colon_effort else raw
    raw_prefix = (raw_upstream or "").strip()
    if h in MULTI_UPSTREAM_HARNESSES and raw_prefix and wire_model:
        if not wire_model.lower().startswith(f"{raw_prefix.lower()}/") and (
            "/" not in wire_model or bool(explicit_route and normalize_route_name(wire_model.split("/", 1)[0]) != explicit_route)
        ):
            wire_model = f"{raw_prefix}/{wire_model}"

    visible_model = model_without_route if display_route else stripped
    base_for_name = variant_base if variant_effort else visible_model
    display_name = short_model_name(base_for_name) or short_model_name(raw) or raw

    return ParsedModelRef(
        wire_model=wire_model,
        base_model=base_for_name,
        display_name=display_name,
        upstream_provider=upstream,
        display_route=display_route,
        effort=effort,
    )


def default_efforts_for_harness(harness: str | None) -> tuple[list[str], str | None]:
    """Fallback orthogonal effort levels and default for a harness."""
    h = (harness or "").strip().lower()
    if h in PER_MODEL_EFFORT_HARNESSES:
        return [], None
    levels = HARNESS_EFFORT_LEVELS.get(h)
    if not levels:
        return [], None
    return list(levels), HARNESS_DEFAULT_EFFORT.get(h)


def filter_efforts_for_harness(harness: str | None, levels: Iterable[str]) -> list[str]:
    """Keep only effort levels valid for the harness (including variant harnesses)."""
    cleaned = sort_efforts(levels)
    if not cleaned:
        return []
    h = (harness or "").strip().lower()
    if h in VARIANT_EFFORT_HARNESSES:
        allowed_variant = VARIANT_EFFORT_LEVELS_BY_HARNESS.get(h)
        if not allowed_variant:
            return cleaned
        allowed_set = set(allowed_variant)
        return [level for level in cleaned if level in allowed_set]
    allowed = HARNESS_EFFORT_LEVELS.get(h)
    if not allowed:
        return []
    allowed_set = set(allowed)
    return [level for level in cleaned if level in allowed_set]


def resolve_console_effort(
    provider: str,
    requested: str | None,
    *,
    allow_clear: bool = False,
) -> str | None:
    """Validate and resolve a Console reasoning effort for a harness."""
    harness = (provider or "").strip().lower()
    levels = HARNESS_EFFORT_LEVELS.get(harness)
    effort = (requested or "").strip().lower() or None
    if levels is None:
        if effort is not None:
            raise ValueError(f"{harness or provider} Console sessions do not take a reasoning effort")
        return None
    if effort is None:
        if allow_clear:
            return None
        return HARNESS_DEFAULT_EFFORT.get(harness)
    if effort not in levels:
        raise ValueError(f"effort must be one of: {', '.join(levels)}")
    return effort


def group_variant_model_rows(
    harness: str | None,
    rows: list[dict[str, Any]],
    *,
    preferred_default_effort: str | None = None,
) -> list[dict[str, Any]]:
    """Collapse variant ids (e.g. gemini-4-neon-medium/high/xhigh) on Cursor/Antigravity.

    Every row carrying a recognized effort suffix for the harness (including a
    singleton like `gemini-4-hydrogen-xhigh`) emits a unified row with `efforts`
    and `effort_variants` so the split capsule never hides the active tier.
    Suffix-less rows (e.g. `gemini-4-argon`) are returned untouched.
    """
    h = (harness or "").strip().lower()
    if h not in VARIANT_EFFORT_HARNESSES or not rows:
        return rows

    preferred = (preferred_default_effort or "").strip().lower() or None

    # First pass: bucket candidates by base slug (case-insensitive).
    buckets: dict[str, list[tuple[int, str, dict[str, Any]]]] = {}
    for idx, row in enumerate(rows):
        base, effort = split_variant_effort(str(row.get("model") or ""), h)
        if effort and base:
            buckets.setdefault(base.casefold(), []).append((idx, effort, row))

    merged_indices: set[int] = set()
    first_index_to_merged: dict[int, dict[str, Any]] = {}
    for entries in buckets.values():
        first_idx = entries[0][0]
        variants: dict[str, str] = {}
        latest_used = None
        latest_used_effort: str | None = None
        source = "history"
        device_id = entries[0][2]["device_id"]
        base_slug = split_variant_effort(str(entries[0][2]["model"]), h)[0]
        for idx, effort, row in entries:
            merged_indices.add(idx)
            variants.setdefault(effort, str(row["model"]))
            if row.get("source") == "machine":
                source = "machine"
                device_id = row["device_id"]
            used_at = row.get("last_used_at")
            if used_at is not None and (latest_used is None or used_at > latest_used):
                latest_used = used_at
                latest_used_effort = effort
        ordered_efforts = sort_efforts(variants.keys())
        if preferred and preferred in ordered_efforts:
            default_effort = preferred
        elif latest_used_effort and latest_used_effort in ordered_efforts:
            default_effort = latest_used_effort
        elif "high" in ordered_efforts:
            default_effort = "high"
        elif "medium" in ordered_efforts:
            default_effort = "medium"
        else:
            default_effort = ordered_efforts[0]
        canonical_wire = variants.get(default_effort) or str(entries[0][2]["model"])
        first_index_to_merged[first_idx] = {
            "model": canonical_wire,
            "label": base_slug,
            "source": source,
            "device_id": device_id,
            "last_used_at": latest_used,
            "upstream_provider": None,
            "efforts": ordered_efforts,
            "default_effort": default_effort,
            "effort_variants": {lvl: variants[lvl] for lvl in ordered_efforts},
        }

    out: list[dict[str, Any]] = []
    for idx, row in enumerate(rows):
        if idx in first_index_to_merged:
            out.append(first_index_to_merged[idx])
        elif idx not in merged_indices:
            out.append(row)
    return out


def raw_provider_label(mapping: Mapping[str, Any], key: str) -> str | None:
    value = mapping.get(key)
    return value.strip() if isinstance(value, str) and value.strip() else None
