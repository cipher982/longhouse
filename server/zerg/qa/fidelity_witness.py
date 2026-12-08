"""Pure-stdlib fidelity witness verifier, Rust engine CLI runner, and oracles.

Splits provider verification into two decoupled stages:
  1. Record (rare, per provider CLI pin bump): real provider CLI + scripted_model_server
     produces raw bytes (JSONL + sidecars + runtime hooks) and a ground-truth ledger.
  2. Replay (every commit, milliseconds): feed recorded bytes through the real
     longhouse-engine binary, verify incremental `--offset` chunk-splitting equivalence,
     replay through LiveCatalog (see `tests_lite/fidelity_witness_harness.py`), and
     assert universal invariants, ground-truth ledger expectations, and cross-provider
     differential parity.

Zero subject imports (strictly stdlib), zero LLM calls, zero sleeps, zero TUI scraping.
"""

from __future__ import annotations

import bisect
import itertools
import json
import os
import re
import shutil
import subprocess
import tempfile
from collections.abc import Mapping
from collections.abc import Sequence
from dataclasses import dataclass
from dataclasses import field
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any

SCHEMA_VERSION = 1
RAW_XML_ENTITY_RE = re.compile(r"&(?:amp|lt|gt|quot|apos|#\d+|#x[0-9a-fA-F]+);")
LEGACY_DELEGATION_NOUN_RE = re.compile(r"\b(?:subagents?|shells?)\b", re.IGNORECASE)
_REPO_ROOT = Path(__file__).resolve().parents[3]
DEFAULT_WITNESS_ROOT = _REPO_ROOT / "server" / "tests_lite" / "fixtures" / "fidelity_witnesses"


@dataclass
class WitnessCheckFailure:
    layer: str
    checkpoint: str
    invariant: str
    detail: str


@dataclass
class CheckpointObservation:
    name: str
    workspace: dict[str, Any]
    subagents: list[dict[str, Any]]
    child_workspaces: dict[str, dict[str, Any]] = field(default_factory=dict)
    failures: list[WitnessCheckFailure] = field(default_factory=list)


@dataclass
class ReplayResult:
    provider: str
    scenario_id: str
    cli_version: str
    engine_mode: str  # "live_rust_engine" | "precomputed_fallback"
    checkpoints: dict[str, CheckpointObservation] = field(default_factory=dict)
    failures: list[WitnessCheckFailure] = field(default_factory=list)
    chunk_split_checked: bool = False
    torture_modes_passed: list[str] = field(default_factory=list)

    @property
    def ok(self) -> bool:
        return not self.failures


def resolve_engine_binary(*, allow_installed: bool = False) -> Path | None:
    """Locate the compiled longhouse-engine binary, preferring current-branch builds.

    An explicit ``LONGHOUSE_ENGINE_BIN`` that does not point to an executable
    raises ``FileNotFoundError`` instead of silently falling back to a stale
    artifact.
    """
    explicit = os.environ.get("LONGHOUSE_ENGINE_BIN")
    if explicit:
        candidate = Path(explicit)
        if not (candidate.is_file() and os.access(candidate, os.X_OK)):
            raise FileNotFoundError(f"LONGHOUSE_ENGINE_BIN does not point to an executable binary: {explicit!r}")
        return candidate
    for rel in (
        ".build/cargo-target/ci-test/longhouse-engine",
        ".build/cargo-target/debug/longhouse-engine",
        ".build/cargo-target/release/longhouse-engine",
        "engine/target/debug/longhouse-engine",
        "engine/target/release/longhouse-engine",
    ):
        candidate = _REPO_ROOT / rel
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
    if allow_installed:
        found = shutil.which("longhouse-engine")
        if found:
            return Path(found)
    return None


def run_engine_parse(
    binary: Path,
    source_path: Path,
    *,
    provider: str,
    mode: str,
    offset: int = 0,
    timeout_s: int = 30,
) -> list[dict[str, Any]]:
    """Invoke `longhouse-engine parse --dump-events|--dump-facts` and parse JSONL stdout."""
    flag = "--dump-events" if mode == "events" else "--dump-facts"
    argv = [
        str(binary),
        "parse",
        "--provider",
        provider,
        "--offset",
        str(offset),
        flag,
        str(source_path),
    ]
    completed = subprocess.run(argv, text=True, capture_output=True, check=False, timeout=timeout_s)
    if completed.returncode != 0:
        raise RuntimeError(f"longhouse-engine parse failed (rc={completed.returncode}): {completed.stderr.strip()}")
    rows: list[dict[str, Any]] = []
    for line in completed.stdout.splitlines():
        stripped = line.strip()
        if not stripped or not stripped.startswith("{"):
            continue
        try:
            obj = json.loads(stripped)
        except ValueError as exc:
            raise RuntimeError(f"longhouse-engine parse emitted malformed JSON line: {stripped[:200]!r}") from exc
        if not isinstance(obj, dict) or "bytes_processed" in obj:
            continue
        rows.append(obj)
    return rows


def stage_witness_session(staging_dir: Path, session_spec: Mapping[str, Any]) -> Path:
    """Write a witness session's JSONL lines and sidecars to disk for real Rust parsing."""
    filename = str(session_spec.get("filename") or f"{session_spec['key']}.jsonl")
    raw_lines = session_spec.get("raw_jsonl") or []
    raw_bytes = ("\n".join(line if isinstance(line, str) else json.dumps(line, separators=(",", ":")) for line in raw_lines) + "\n").encode(
        "utf-8"
    )
    target = staging_dir / filename
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_bytes(raw_bytes)
    for sidecar_name, sidecar_body in (session_spec.get("sidecars") or {}).items():
        sidecar_path = target.parent / str(sidecar_name)
        sidecar_path.parent.mkdir(parents=True, exist_ok=True)
        if isinstance(sidecar_body, str):
            sidecar_path.write_text(sidecar_body, encoding="utf-8")
        else:
            sidecar_path.write_text(json.dumps(sidecar_body, separators=(",", ":")), encoding="utf-8")
    return target


def verify_chunk_split_equivalence(
    binary: Path,
    source_path: Path,
    *,
    provider: str,
) -> list[WitnessCheckFailure]:
    """Property check: incremental `--offset` parsing must match whole-file parsing."""
    raw = source_path.read_bytes()
    lines = raw.splitlines(keepends=True)
    if len(lines) < 2:
        return []
    whole_facts = run_engine_parse(binary, source_path, provider=provider, mode="facts", offset=0)
    split_indices = sorted({1, len(lines) // 2, len(lines) - 1})
    failures: list[WitnessCheckFailure] = []
    for split_idx in split_indices:
        split_offset = sum(len(line) for line in lines[:split_idx])
        with tempfile.TemporaryDirectory(prefix="lh-chunk-prefix-") as tmp:
            tmp_path = Path(tmp)
            prefix_path = tmp_path / source_path.name
            prefix_path.write_bytes(raw[:split_offset])
            for sibling in source_path.parent.iterdir():
                if sibling == source_path:
                    continue
                dest = tmp_path / sibling.name
                if sibling.is_dir():
                    shutil.copytree(sibling, dest)
                elif sibling.is_file():
                    shutil.copyfile(sibling, dest)
            prefix_facts = run_engine_parse(binary, prefix_path, provider=provider, mode="facts", offset=0)
        suffix_facts = run_engine_parse(binary, source_path, provider=provider, mode="facts", offset=split_offset)
        combined = _dedupe_facts(prefix_facts + suffix_facts)
        if _canonical_fact_signatures(combined) != _canonical_fact_signatures(whole_facts):
            failures.append(
                WitnessCheckFailure(
                    layer="engine_parser",
                    checkpoint=f"chunk_split_line_{split_idx}",
                    invariant="chunk_split_equivalence",
                    detail=(
                        f"Incremental parse split at line {split_idx} (byte {split_offset}) produced "
                        f"{len(combined)} facts vs {len(whole_facts)} whole-file facts."
                    ),
                )
            )
    return failures


def _fact_offset(fact: Mapping[str, Any]) -> int:
    raw = fact.get("source_offset") if fact.get("source_offset") is not None else fact.get("source_position")
    return int(raw or 0)


def _dedupe_facts(facts: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]]:
    seen: set[str] = set()
    out: list[dict[str, Any]] = []
    for fact in facts:
        sig = json.dumps(
            {"kind": fact.get("kind"), "source_offset": _fact_offset(fact), "payload": fact.get("payload")},
            sort_keys=True,
            separators=(",", ":"),
        )
        if sig in seen:
            continue
        seen.add(sig)
        out.append(dict(fact))
    return out


def _canonical_fact_signatures(facts: Sequence[Mapping[str, Any]]) -> list[tuple[str, int, str]]:
    sigs = [
        (
            str(fact.get("kind") or ""),
            _fact_offset(fact),
            json.dumps(fact.get("payload") or {}, sort_keys=True, separators=(",", ":")),
        )
        for fact in facts
    ]
    sigs.sort()
    return sigs


def verify_precomputed_fact_parity(
    *,
    session_key: str,
    live_facts: Sequence[Mapping[str, Any]],
    precomputed_facts: Sequence[Mapping[str, Any]],
) -> list[WitnessCheckFailure]:
    """Ensure stored precomputed_facts match the current compiled Rust engine (catch fixture drift)."""
    if _canonical_fact_signatures(live_facts) == _canonical_fact_signatures(precomputed_facts):
        return []
    return [
        WitnessCheckFailure(
            layer="engine_parser",
            checkpoint=f"precomputed_parity_{session_key}",
            invariant="precomputed_fact_parity",
            detail=(
                f"Session {session_key!r}: live Rust engine produced {len(live_facts)} facts "
                f"vs {len(precomputed_facts)} stored precomputed_facts (regenerate fixture)."
            ),
        )
    ]


def load_witness(path: Path) -> dict[str, Any]:
    data = json.loads(path.read_text(encoding="utf-8"))
    if not isinstance(data, dict) or data.get("schema_version") != SCHEMA_VERSION:
        raise ValueError(f"{path}: expected witness schema_version={SCHEMA_VERSION}")
    for required in ("provider", "scenario_id", "sessions", "checkpoints"):
        if required not in data:
            raise ValueError(f"{path}: missing required key {required!r}")
    return data


def discover_witnesses(root: Path = DEFAULT_WITNESS_ROOT) -> list[Path]:
    if not root.is_dir():
        return []
    return sorted(root.glob("*/*.witness.json"))


def shift_timestamp(base_now: datetime, raw_ts: Any, *, default_offset_s: float = 0.0) -> datetime:
    """Resolve relative offset seconds (number) or ISO string against base_now."""
    if isinstance(raw_ts, (int, float)):
        return base_now + timedelta(seconds=float(raw_ts))
    if isinstance(raw_ts, str) and raw_ts.strip():
        parsed = datetime.fromisoformat(raw_ts.strip().replace("Z", "+00:00"))
        return parsed.replace(tzinfo=UTC) if parsed.tzinfo is None else parsed.astimezone(UTC)
    return base_now + timedelta(seconds=default_offset_s)


def substitute_placeholders(value: Any, replacements: Mapping[str, str], *, base_now: datetime) -> Any:
    if isinstance(value, str):
        if value.startswith("@now"):
            offset = value[4:].strip()
            delta = float(offset) if offset else 0.0
            return (base_now + timedelta(seconds=delta)).isoformat()
        out = value
        for k, v in replacements.items():
            out = out.replace(k, v)
        return out
    if isinstance(value, list):
        return [substitute_placeholders(item, replacements, base_now=base_now) for item in value]
    if isinstance(value, dict):
        return {k: substitute_placeholders(v, replacements, base_now=base_now) for k, v in value.items()}
    return value


def engine_events_to_render_dicts(
    raw_lines: Sequence[bytes],
    engine_events: Sequence[Mapping[str, Any]],
    *,
    thread_id: str,
    base_now: datetime,
) -> list[dict[str, Any]]:
    starts = [0, *itertools.accumulate(len(line) for line in raw_lines[:-1])] if raw_lines else []
    subordinals: dict[int, int] = {}
    records: list[dict[str, Any]] = []
    epoch = datetime(1970, 1, 1, tzinfo=UTC)
    for idx, ev in enumerate(engine_events):
        offset = int(ev.get("source_offset") or 0)
        raw_ordinal = max(0, bisect.bisect_right(starts, offset) - 1) if starts else 0
        subordinal = subordinals.get(offset, 0)
        subordinals[offset] = subordinal + 1
        ts = shift_timestamp(base_now, ev.get("timestamp"), default_offset_s=idx)
        order_time_us = int((ts - epoch) // timedelta(microseconds=1))
        item = ev.get("item") if isinstance(ev.get("item"), Mapping) else {}
        interaction_kind = ev.get("interaction_kind")
        if not interaction_kind and isinstance(item, Mapping):
            kind = str(item.get("kind") or "")
            if kind == "reasoning":
                interaction_kind = "provider_reasoning"
            elif kind == "notification":
                interaction_kind = "provider_notification"
            elif kind == "compaction":
                interaction_kind = "compaction_boundary"
        raw_type = str(ev.get("raw_type") or "")
        if not interaction_kind and raw_type in {"claude_task_notification", "queue_operation"}:
            interaction_kind = "provider_notification"
        records.append(
            {
                "event_id": str(ev.get("uuid") or f"ev-{idx}"),
                "order_time_us": order_time_us,
                "source_position": offset,
                "event_subordinal": subordinal,
                "role": str(ev.get("role") or "assistant"),
                "content_text": ev.get("content_text"),
                "tool_name": ev.get("tool_name"),
                "tool_input_json": ev.get("tool_input_json"),
                "tool_output_text": ev.get("tool_output_text"),
                "tool_call_id": ev.get("tool_call_id"),
                "interaction_kind": interaction_kind,
                "thread_id": thread_id,
                "branch_kind": None,
                "raw_record_ordinal": raw_ordinal,
                "item": ({str(k): str(v) for k, v in item.items() if v is not None} if isinstance(item, Mapping) and item else None),
            }
        )
    records.sort(key=lambda r: (r["order_time_us"], r["source_position"], r["event_subordinal"], r["event_id"]))
    return records


def check_universal_invariants(
    *,
    checkpoint: str,
    workspace: Mapping[str, Any],
    subagents: Sequence[Mapping[str, Any]],
) -> list[WitnessCheckFailure]:
    """Stateless, provider-agnostic invariants that must hold at every checkpoint."""
    failures: list[WitnessCheckFailure] = []
    session = workspace.get("session") if isinstance(workspace.get("session"), Mapping) else {}
    state = session.get("session_state") if isinstance(session.get("session_state"), Mapping) else {}
    delegation = state.get("delegation") if isinstance(state.get("delegation"), Mapping) else {}
    projection = workspace.get("projection") if isinstance(workspace.get("projection"), Mapping) else {}
    items = projection.get("items") if isinstance(projection.get("items"), list) else []

    # 1. No raw XML entities or raw <task-notification> markup in served notice/item text
    # (checks both top-level task_notification fields and multi-entry entries[]).
    for row in items:
        ev = row.get("event") if isinstance(row, Mapping) and isinstance(row.get("event"), Mapping) else {}
        tn = ev.get("task_notification") if isinstance(ev.get("task_notification"), Mapping) else None
        if tn is not None:
            tn_containers: list[Mapping[str, Any]] = [tn]
            if isinstance(tn.get("entries"), list):
                tn_containers.extend(entry for entry in tn["entries"] if isinstance(entry, Mapping))
            for container in tn_containers:
                for field_name in ("summary", "stream_label"):
                    val = container.get(field_name)
                    if isinstance(val, str) and (RAW_XML_ENTITY_RE.search(val) or "<task-notification>" in val):
                        failures.append(
                            WitnessCheckFailure(
                                layer="projection",
                                checkpoint=checkpoint,
                                invariant="no_raw_xml_entities",
                                detail=f"Event {ev.get('id')} task_notification.{field_name} leaked raw XML: {val[:120]!r}",
                            )
                        )
        if ev.get("interaction_kind") == "provider_notification":
            text = ev.get("content_text")
            if isinstance(text, str) and (RAW_XML_ENTITY_RE.search(text) or "<task-notification>" in text):
                failures.append(
                    WitnessCheckFailure(
                        layer="projection",
                        checkpoint=checkpoint,
                        invariant="no_raw_xml_entities",
                        detail=f"Notice event {ev.get('id')} content_text leaked raw XML: {text[:120]!r}",
                    )
                )

    # 2. Active vs recent_items disjointness (reversible retirement) and internal exclusion.
    active_items = delegation.get("items") if isinstance(delegation.get("items"), list) else []
    recent_items = delegation.get("recent_items") if isinstance(delegation.get("recent_items"), list) else []
    active_ids = {str(it.get("id")) for it in active_items if isinstance(it, Mapping) and it.get("id")}
    recent_ids = {str(it.get("id")) for it in recent_items if isinstance(it, Mapping) and it.get("id")}
    overlap = active_ids & recent_ids
    if overlap:
        failures.append(
            WitnessCheckFailure(
                layer="catalogd_reconciliation",
                checkpoint=checkpoint,
                invariant="reversible_retirement_disjoint",
                detail=f"Delegation IDs present in both items and recent_items: {sorted(overlap)}",
            )
        )
    non_internal_count = sum(1 for it in active_items if isinstance(it, Mapping) and not it.get("internal"))
    if isinstance(delegation.get("items"), list) and delegation.get("count") != non_internal_count:
        failures.append(
            WitnessCheckFailure(
                layer="state_projector",
                checkpoint=checkpoint,
                invariant="internal_excluded_from_count",
                detail=f"delegation.count={delegation.get('count')} != non-internal items count {non_internal_count}",
            )
        )

    # 3. Unified nouns in delegated presentation labels (agent/command/monitor, never subagent/shell).
    # Scoped to delegated_work / *_with_background so tool phrases like "Running a subagent" never false-fail.
    presentation = state.get("presentation") if isinstance(state.get("presentation"), Mapping) else {}
    primary = presentation.get("primary") if isinstance(presentation.get("primary"), Mapping) else {}
    primary_key = str(primary.get("key") or "")
    primary_label = primary.get("label")
    if (
        (primary_key == "delegated_work" or primary_key.endswith("_with_background"))
        and isinstance(primary_label, str)
        and LEGACY_DELEGATION_NOUN_RE.search(primary_label)
    ):
        failures.append(
            WitnessCheckFailure(
                layer="state_contract",
                checkpoint=checkpoint,
                invariant="unified_delegation_nouns",
                detail=f"presentation.primary.label used legacy noun: {primary_label!r}",
            )
        )

    # 4. Usage percent denominator consistency when context_window and compaction_threshold differ.
    usage = session.get("usage_latest") if isinstance(session.get("usage_latest"), Mapping) else None
    if usage is not None:
        cw = usage.get("context_window")
        ct = usage.get("context_tokens")
        cap = usage.get("compaction_threshold")
        pct = usage.get("used_percent")
        if (
            type(cw) is int
            and cw > 0
            and type(ct) is int
            and ct > 0
            and type(cap) is int
            and cap != cw
            and isinstance(pct, (int, float))
            and not isinstance(pct, bool)
        ):
            expected_pct = round((ct / cw) * 100.0, 1)
            if abs(float(pct) - expected_pct) > 0.15:
                failures.append(
                    WitnessCheckFailure(
                        layer="hud_projection",
                        checkpoint=checkpoint,
                        invariant="context_window_denominator_honesty",
                        detail=f"used_percent={pct} disagrees with {ct}/{cw}={expected_pct}% (compaction_threshold={cap})",
                    )
                )

    # 5. Subagent child descriptions must survive as titles.
    for child in subagents:
        if not isinstance(child, Mapping):
            continue
        desc = str(child.get("description") or "").strip()
        title = str(child.get("title") or "").strip()
        if desc and not title:
            failures.append(
                WitnessCheckFailure(
                    layer="subagents_read",
                    checkpoint=checkpoint,
                    invariant="subagent_title_from_description",
                    detail=f"Child {child.get('session_id')} has description={desc!r} but empty title",
                )
            )

    # 6. Claude Console delegation items must never fall through to untyped "other".
    provider = str(session.get("provider") or "").strip().lower()
    if (
        provider == "claude"
        and delegation.get("source") == "claude_console"
        and delegation.get("state") == "pending"
        and any(isinstance(it, Mapping) and not it.get("internal") and it.get("kind") == "other" for it in active_items)
    ):
        failures.append(
            WitnessCheckFailure(
                layer="state_projector",
                checkpoint=checkpoint,
                invariant="no_untyped_claude_console_delegation",
                detail=f"claude_console delegation downgraded items to kind='other': {delegation.get('kinds')}",
            )
        )
    return failures


def check_checkpoint_ledger(
    *,
    checkpoint_spec: Mapping[str, Any],
    workspace: Mapping[str, Any],
    subagents: Sequence[Mapping[str, Any]],
    child_workspaces: Mapping[str, Mapping[str, Any]] | None = None,
) -> list[WitnessCheckFailure]:
    """Assert ground-truth ledger expectations for one witness checkpoint."""
    name = str(checkpoint_spec["name"])
    expect = checkpoint_spec.get("expect") if isinstance(checkpoint_spec.get("expect"), Mapping) else {}
    failures: list[WitnessCheckFailure] = []
    session = workspace.get("session") or {}
    state = session.get("session_state") or {}
    delegation = state.get("delegation") or {}
    projection = workspace.get("projection") or {}
    items = projection.get("items") or []

    if "delegation_state" in expect and delegation.get("state") != expect["delegation_state"]:
        failures.append(
            WitnessCheckFailure(
                layer="state_projector",
                checkpoint=name,
                invariant="ledger_delegation_state",
                detail=f"Expected delegation.state={expect['delegation_state']!r}, got {delegation.get('state')!r}",
            )
        )
    if "delegation_count" in expect and delegation.get("count") != expect["delegation_count"]:
        failures.append(
            WitnessCheckFailure(
                layer="state_projector",
                checkpoint=name,
                invariant="ledger_delegation_count",
                detail=f"Expected delegation.count={expect['delegation_count']!r}, got {delegation.get('count')!r}",
            )
        )
    if "active_item_ids" in expect:
        actual_ids = {str(it.get("id")) for it in (delegation.get("items") or []) if not it.get("internal")}
        expected_ids = set(expect["active_item_ids"])
        if actual_ids != expected_ids:
            failures.append(
                WitnessCheckFailure(
                    layer="catalogd_reconciliation",
                    checkpoint=name,
                    invariant="ledger_active_item_ids",
                    detail=f"Expected active IDs {sorted(expected_ids)}, got {sorted(actual_ids)}",
                )
            )
    if "active_agent_descriptions" in expect:
        actual_descs = {
            str(it.get("description") or "").strip()
            for it in (delegation.get("items") or [])
            if it.get("kind") in {"subagent", "agent", "teammate"} and not it.get("internal")
        }
        expected_descs = set(expect["active_agent_descriptions"])
        if not expected_descs.issubset(actual_descs):
            failures.append(
                WitnessCheckFailure(
                    layer="state_projector",
                    checkpoint=name,
                    invariant="ledger_active_agent_descriptions",
                    detail=f"Expected agent descriptions {sorted(expected_descs)} subset of {sorted(actual_descs)}",
                )
            )
    if "recent_item_ids_absent" in expect:
        recent_ids = {str(it.get("id")) for it in (delegation.get("recent_items") or [])}
        leaked = recent_ids & set(expect["recent_item_ids_absent"])
        if leaked:
            failures.append(
                WitnessCheckFailure(
                    layer="catalogd_reconciliation",
                    checkpoint=name,
                    invariant="ledger_recent_absent",
                    detail=f"Resumed IDs still stuck in recent_items: {sorted(leaked)}",
                )
            )
    if "forbidden_timeline_substrings" in expect:
        all_texts = [
            str(ev.get("content_text") or "") + " " + json.dumps(ev.get("task_notification") or {})
            for row in items
            for ev in [row.get("event") or {}]
        ]
        joined = "\n".join(all_texts)
        for needle in expect["forbidden_timeline_substrings"]:
            if needle in joined:
                failures.append(
                    WitnessCheckFailure(
                        layer="projection",
                        checkpoint=name,
                        invariant="ledger_forbidden_timeline_substring",
                        detail=f"Forbidden substring {needle!r} leaked onto parent timeline",
                    )
                )
    if "required_timeline_substrings" in expect:
        all_texts = [
            str(ev.get("content_text") or "") + " " + json.dumps(ev.get("task_notification") or {})
            for row in items
            for ev in [row.get("event") or {}]
        ]
        joined = "\n".join(all_texts)
        for needle in expect["required_timeline_substrings"]:
            if needle not in joined:
                failures.append(
                    WitnessCheckFailure(
                        layer="projection",
                        checkpoint=name,
                        invariant="ledger_required_timeline_substring",
                        detail=f"Expected substring {needle!r} missing from parent timeline",
                    )
                )
    if "turn_end_pending_agents" in expect:
        turn_ends = [
            row["event"]["turn_end"]
            for row in items
            if isinstance(row.get("event"), Mapping) and isinstance(row["event"].get("turn_end"), Mapping)
        ]
        if not turn_ends or turn_ends[-1].get("pending_background_agents") != expect["turn_end_pending_agents"]:
            failures.append(
                WitnessCheckFailure(
                    layer="hud_projection",
                    checkpoint=name,
                    invariant="ledger_turn_end_pending_agents",
                    detail=(
                        f"Expected tail turn_end.pending_background_agents={expect['turn_end_pending_agents']}, "
                        f"got {turn_ends[-1] if turn_ends else None}"
                    ),
                )
            )
    if "usage_used_percent" in expect:
        usage = session.get("usage_latest") if isinstance(session.get("usage_latest"), Mapping) else {}
        actual_pct = usage.get("used_percent")
        try:
            pct_matches = actual_pct is not None and abs(float(actual_pct) - float(expect["usage_used_percent"])) <= 0.05
        except (TypeError, ValueError):
            pct_matches = False
        if not pct_matches:
            failures.append(
                WitnessCheckFailure(
                    layer="hud_projection",
                    checkpoint=name,
                    invariant="ledger_usage_used_percent",
                    detail=f"Expected usage_latest.used_percent={expect['usage_used_percent']}, got {actual_pct}",
                )
            )
    if "compaction_threshold" in expect:
        usage = session.get("usage_latest") if isinstance(session.get("usage_latest"), Mapping) else {}
        actual_cap = usage.get("compaction_threshold")
        if actual_cap != expect["compaction_threshold"]:
            failures.append(
                WitnessCheckFailure(
                    layer="hud_projection",
                    checkpoint=name,
                    invariant="ledger_compaction_threshold",
                    detail=f"Expected usage_latest.compaction_threshold={expect['compaction_threshold']}, got {actual_cap}",
                )
            )
    if "child_live_status" in expect:
        status_by_title = {str(c.get("title") or "").strip(): c.get("live_status") for c in subagents if isinstance(c, Mapping)}
        for child_title, want_status in expect["child_live_status"].items():
            got_status = status_by_title.get(child_title)
            if got_status != want_status:
                failures.append(
                    WitnessCheckFailure(
                        layer="subagents_read",
                        checkpoint=name,
                        invariant="ledger_child_live_status",
                        detail=f"Expected subagent {child_title!r} live_status={want_status!r}, got {got_status!r}",
                    )
                )
    if "subagent_titles" in expect:
        actual_titles = {str(c.get("title") or "").strip() for c in subagents}
        expected_titles = set(expect["subagent_titles"])
        if not expected_titles.issubset(actual_titles):
            failures.append(
                WitnessCheckFailure(
                    layer="subagents_read",
                    checkpoint=name,
                    invariant="ledger_subagent_titles",
                    detail=f"Expected subagent titles {sorted(expected_titles)} subset of {sorted(actual_titles)}",
                )
            )
    if "child_workspace_titles" in expect:
        actual_child_titles = {
            str(((cw.get("session") or {}).get("timeline_title") or (cw.get("session") or {}).get("summary_title") or "")).strip()
            for cw in (child_workspaces or {}).values()
        }
        expected_child_titles = set(expect["child_workspace_titles"])
        if not expected_child_titles.issubset(actual_child_titles):
            failures.append(
                WitnessCheckFailure(
                    layer="subagents_read",
                    checkpoint=name,
                    invariant="ledger_child_workspace_titles",
                    detail=f"Expected child workspace titles {sorted(expected_child_titles)} subset of {sorted(actual_child_titles)}",
                )
            )
    return failures


def verify_cross_provider_differential(
    results: Sequence[ReplayResult],
    *,
    checkpoint_name: str,
    expected_active_agents: int,
) -> list[WitnessCheckFailure]:
    """Cross-provider differential oracle: same canonical scenario -> identical served contract."""
    failures: list[WitnessCheckFailure] = []
    if len(results) < 2:
        return failures
    observed_signatures: dict[str, tuple[str | None, int]] = {}
    for res in results:
        obs = res.checkpoints.get(checkpoint_name)
        if obs is None:
            failures.append(
                WitnessCheckFailure(
                    layer="cross_provider_differential",
                    checkpoint=checkpoint_name,
                    invariant="checkpoint_present",
                    detail=f"Provider {res.provider!r} missing checkpoint {checkpoint_name!r}",
                )
            )
            continue
        delegation = ((obs.workspace.get("session") or {}).get("session_state") or {}).get("delegation") or {}
        state_val = delegation.get("state")
        if state_val != "pending":
            failures.append(
                WitnessCheckFailure(
                    layer="cross_provider_differential",
                    checkpoint=checkpoint_name,
                    invariant="delegation_pending_parity",
                    detail=f"Provider {res.provider!r} projected delegation.state={state_val!r}, expected 'pending'",
                )
            )
        agents = [
            it
            for it in (delegation.get("items") or [])
            if isinstance(it, Mapping) and it.get("kind") in {"subagent", "agent", "teammate"} and not it.get("internal")
        ]
        observed_signatures[res.provider] = (state_val if isinstance(state_val, str) else None, len(agents))
        if len(agents) != expected_active_agents:
            failures.append(
                WitnessCheckFailure(
                    layer="cross_provider_differential",
                    checkpoint=checkpoint_name,
                    invariant="active_agent_count_parity",
                    detail=f"Provider {res.provider!r} projected {len(agents)} active agents, expected {expected_active_agents}",
                )
            )
        for agent in agents:
            if not str(agent.get("description") or "").strip():
                failures.append(
                    WitnessCheckFailure(
                        layer="cross_provider_differential",
                        checkpoint=checkpoint_name,
                        invariant="agent_description_parity",
                        detail=f"Provider {res.provider!r} agent {agent.get('id')!r} has empty description",
                    )
                )
            if not str(agent.get("session_id") or "").strip():
                failures.append(
                    WitnessCheckFailure(
                        layer="cross_provider_differential",
                        checkpoint=checkpoint_name,
                        invariant="agent_child_link_parity",
                        detail=f"Provider {res.provider!r} agent {agent.get('id')!r} missing clickable session_id",
                    )
                )
    if len(set(observed_signatures.values())) > 1:
        failures.append(
            WitnessCheckFailure(
                layer="cross_provider_differential",
                checkpoint=checkpoint_name,
                invariant="cross_provider_signature_divergence",
                detail=f"Providers disagreed on canonical delegation signature (state, active_agents): {observed_signatures}",
            )
        )
    return failures


def export_session_replay_tape(result: ReplayResult, *, output_path: Path) -> Path:
    """Export real server-projected checkpoints into a session-replay tape JSON."""
    steps: list[dict[str, Any]] = []
    for idx, (cp_name, obs) in enumerate(result.checkpoints.items()):
        session = obs.workspace.get("session") or {}
        state = session.get("session_state") or {}
        steps.append(
            {
                "at": (idx + 1) * 400,
                "step": {
                    "kind": "workspace_snapshot",
                    "checkpoint": cp_name,
                    "session_state": state,
                    "pending_background_agent_count": session.get("pending_background_agent_count"),
                    "usage_latest": session.get("usage_latest"),
                    "items": (obs.workspace.get("projection") or {}).get("items") or [],
                    "subagents": obs.subagents,
                },
            }
        )
    tape = {
        "name": f"witness-{result.provider}-{result.scenario_id}",
        "provider": result.provider,
        "before": [],
        "subagents": [],
        "steps": steps,
    }
    output_path.parent.mkdir(parents=True, exist_ok=True)
    output_path.write_text(json.dumps(tape, indent=2) + "\n", encoding="utf-8")
    return output_path
