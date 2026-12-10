"""Runtime activity, delegation reconciliation, task notifications, usage, and metadata projections."""

from __future__ import annotations

import hashlib
import json
from collections.abc import Mapping
from collections.abc import Sequence
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from typing import Any

from sqlalchemy import Connection
from sqlalchemy import case
from sqlalchemy import select

from zerg.catalogd.models import RawObject as LiveRawObject
from zerg.catalogd.models import SessionProviderFact
from zerg.catalogd.models import StorageSession
from zerg.catalogd.state_writer import MAX_DELEGATION_VALUE_JSON_BYTES
from zerg.catalogd.state_writer import MAX_VALUE_JSON_BYTES
from zerg.catalogd.state_writer import ReducerFact
from zerg.catalogd.state_writer import _advance_commit_seq
from zerg.catalogd.state_writer import apply_state_from_facts
from zerg.catalogd.store_mixins._common import _RUNTIME_FAILURES_KEPT
from zerg.catalogd.store_mixins._common import _as_aware_utc
from zerg.catalogd.store_mixins._common import _canonical_decimal_str
from zerg.catalogd.store_mixins._common import _decode_json_object
from zerg.catalogd.store_mixins._common import _delegation_payload
from zerg.catalogd.store_mixins._common import _encode_datetime
from zerg.catalogd.store_mixins._common import _parse_iso_utc
from zerg.catalogd.store_mixins._common import _sanitize_runtime_failure
from zerg.catalogd.store_mixins._storage_render import _opaque_source_ids_for_path
from zerg.machine_evidence import canonical_evidence_hash
from zerg.machine_evidence import canonical_value_json
from zerg.managed_phase_contract import working_raw_phases
from zerg.models.live_store import LiveSessionRun
from zerg.models.live_store import LiveSessionState
from zerg.models.live_store import LiveSessionThread
from zerg.models.live_store import LiveSessionThreadAlias


def _runtime_activity_facts(
    connection,
    *,
    events: list[Any],
    updated_runtime_keys: set[str],
) -> list[ReducerFact]:
    """Promote accepted runtime phase events into the served fact reducer.

    Runtime events already update the authoritative ``LiveRuntimeState`` row.
    The served session contract intentionally ignores that row, so failing to
    reduce the same accepted event left short Console turns with zero canonical
    activity heads.  Bind every promoted event to its exact durable run before
    it can become served evidence.
    """

    from zerg.services.session_runtime import phase_freshness_ms

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    facts: list[ReducerFact] = []
    for event in events:
        if event.runtime_key not in updated_runtime_keys or event.kind != "phase_signal":
            continue
        if event.session_id is None or event.run_id is None:
            continue
        phase = str(event.phase or "").strip().lower()
        freshness_ms = event.freshness_ms if event.freshness_ms is not None else phase_freshness_ms(phase)
        if phase not in {*working_raw_phases(), "blocked", "stalled", "needs_user", "idle"} or freshness_ms is None:
            continue
        session_id = str(event.session_id)
        run_id = str(event.run_id)
        bound = connection.execute(
            select(run_table.c.id)
            .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
            .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
        ).scalar_one_or_none()
        if bound is None:
            continue
        occurred_at = _as_aware_utc(event.occurred_at)
        if occurred_at is None:
            continue
        raw_source = str(event.source or "runtime_event").strip() or "runtime_event"
        value = {
            "authority_class": "provider_runtime",
            "provider": str(event.provider),
            "session_id": session_id,
            "run_id": run_id,
            "kind": phase,
            "raw_kind": phase,
            "tool_name": str(event.tool_name) if event.tool_name else None,
            "source": raw_source,
            "observed_at": occurred_at.isoformat(),
            "valid_until": (occurred_at + timedelta(milliseconds=freshness_ms)).isoformat(),
        }
        dedupe_key = hashlib.sha256(f"runtime-activity:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="activity",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=occurred_at + timedelta(milliseconds=freshness_ms),
                raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
            )
        )
    return facts


#: How long one observed delegation snapshot may speak for the session. Its own
#: clock on purpose: activity expires in 90-600s, but a background agent
#: outlives turns, and a snapshot that vanished while the work continued is the
#: defect this axis exists to fix. The producer may narrow it per observation.
_DELEGATION_DEFAULT_FRESHNESS_MS = 30 * 60 * 1000

#: How long an unfinished worker with no live signal of its own keeps reading
#: as running after its transcript last moved. Long enough for a slow tool
#: call; short enough that a worker that died mid-step stops claiming work.
_UNFINISHED_SUBAGENT_RUNNING_WINDOW = timedelta(minutes=15)

_DELEGATION_KIND_LIMIT = 8

_DELEGATION_COUNT_LIMIT = 256


def _subagent_native_variants(value: Any) -> set[str]:
    text = str(value or "").strip()
    if not text:
        return set()
    variants = {text}
    if text.startswith("agent-"):
        bare = text[len("agent-") :]
        if bare:
            variants.add(bare)
    else:
        variants.add(f"agent-{text}")
    return variants


_LIVE_ACTIVITY_RUNNING_STATES = frozenset({*working_raw_phases(), "executing"})

_LIVE_ACTIVITY_WAITING_STATES = frozenset({"waiting", "blocked", "needs_user", "stalled"})

_LIVE_ACTIVITY_ALL_STATES = _LIVE_ACTIVITY_RUNNING_STATES | _LIVE_ACTIVITY_WAITING_STATES | frozenset({"idle"})


def _extract_activity_head_state(value: Mapping[str, Any]) -> tuple[str | None, str | None, str | None]:
    """Return canonical ``(live_status, tool_name, step_label)`` from an activity FactHead payload."""
    raw_state = next(
        (
            cand_norm
            for cand in (value.get("state"), value.get("kind"), value.get("raw_kind"))
            if (cand_norm := str(cand or "").strip().lower()) in _LIVE_ACTIVITY_ALL_STATES
        ),
        "",
    )
    if not raw_state:
        return None, None, None
    if raw_state in _LIVE_ACTIVITY_RUNNING_STATES:
        live_status = "running"
    elif raw_state in _LIVE_ACTIVITY_WAITING_STATES:
        live_status = "waiting"
    else:
        live_status = "idle"
    raw_tool = value.get("tool_name") or value.get("tool")
    tool_name = raw_tool.strip()[:64] if live_status == "running" and isinstance(raw_tool, str) and raw_tool.strip() else None
    raw_step = value.get("summary") or value.get("detail")
    step_label = raw_step.strip()[:255] if live_status != "idle" and isinstance(raw_step, str) and raw_step.strip() else None
    return live_status, tool_name, step_label


def _enrich_subagent_child_stats(
    connection: Connection,
    *,
    child_ids: list[str],
    now: datetime,
) -> dict[str, dict[str, Any]]:
    """Aggregate child subagent metadata, token usage, duration, and live status."""
    if not child_ids:
        return {}
    from zerg.services.session_state_contract import infer_context_window

    stats: dict[str, dict[str, Any]] = {
        str(cid): {
            "metadata": {},
            "has_usage": False,
            "duration_ms_sum": 0,
            "has_duration": False,
        }
        for cid in child_ids
    }
    fact_table = SessionProviderFact.__table__
    fact_rows = (
        connection.execute(
            select(
                fact_table.c.session_id,
                fact_table.c.kind,
                fact_table.c.payload_json,
            )
            .where(
                fact_table.c.session_id.in_(child_ids),
                fact_table.c.kind.in_(("delegation.metadata", "step.usage", "turn.duration")),
            )
            .order_by(fact_table.c.at.asc(), fact_table.c.source_position.asc(), fact_table.c.id.asc())
        )
        .mappings()
        .all()
    )
    for fact in fact_rows:
        entry = stats.get(str(fact["session_id"]))
        if entry is None:
            continue
        payload = _decode_json_object(fact["payload_json"])
        if not isinstance(payload, dict):
            continue
        kind = str(fact["kind"] or "")
        if kind == "delegation.metadata":
            meta = payload.get("metadata") if isinstance(payload.get("metadata"), Mapping) else payload
            if isinstance(meta, Mapping):
                entry["metadata"].update(dict(meta))
                _copy_delegation_item_metadata(entry, meta, fallback=entry["metadata"])
                if isinstance(meta.get("description"), str) and meta["description"].strip():
                    entry["description"] = meta["description"].strip()[:255]
                elif not entry.get("description"):
                    fallback_name = meta.get("agent_nickname") or meta.get("subagent_name")
                    if isinstance(fallback_name, str) and fallback_name.strip():
                        entry["description"] = fallback_name.strip()[:255]
                if isinstance(meta.get("finished"), bool):
                    entry["finished"] = meta["finished"]
                tool_use_id = meta.get("parent_tool_call_id") or meta.get("tool_use_id") or meta.get("toolUseId")
                if isinstance(tool_use_id, str) and tool_use_id.strip():
                    entry.setdefault("parent_tool_call_id", tool_use_id.strip())
        elif kind == "step.usage":
            if type(payload.get("output_tokens")) is not int:
                continue
            entry["has_usage"] = True
            output_tokens = max(0, int(payload["output_tokens"]))
            if type(payload.get("context_tokens")) is int:
                context_tokens = max(0, int(payload["context_tokens"]))
            else:
                context_tokens = sum(
                    max(0, int(payload[key]))
                    for key in ("input_tokens", "cache_read_input_tokens", "cache_creation_input_tokens")
                    if type(payload.get(key)) is int
                )
            entry["context_tokens"] = context_tokens
            entry["input_tokens"] = context_tokens
            entry["output_tokens"] = output_tokens
            entry["total_tokens"] = context_tokens + output_tokens
            entry["tokens"] = entry["total_tokens"]
            if type(payload.get("context_window")) is int and int(payload["context_window"]) > 0:
                entry["context_window"] = int(payload["context_window"])
            model = payload.get("model")
            if isinstance(model, str) and model.strip() and not entry.get("model"):
                entry["model"] = model.strip()[:128]
        elif kind == "turn.duration":
            dur = payload.get("duration_ms")
            if type(dur) is int and dur >= 0:
                entry["has_duration"] = True
                entry["duration_ms_sum"] += int(dur)

    state_table = LiveSessionState.__table__
    state_rows = (
        connection.execute(
            select(
                state_table.c.session_id,
                state_table.c.activity_kind,
                state_table.c.activity_raw_kind,
                state_table.c.activity_tool,
                state_table.c.activity_observed_at,
                state_table.c.activity_valid_until,
            ).where(
                state_table.c.session_id.in_(child_ids),
                state_table.c.activity_kind.is_not(None),
            )
        )
        .mappings()
        .all()
    )
    for state_row in state_rows:
        sid = str(state_row["session_id"] or "")
        entry = stats.get(sid)
        if entry is None:
            continue
        valid_until = _as_aware_utc(state_row["activity_valid_until"]) if state_row["activity_valid_until"] is not None else None
        if valid_until is not None and valid_until <= now:
            continue
        live_status, tool_name, step_label = _extract_activity_head_state(
            {
                "kind": state_row["activity_kind"],
                "raw_kind": state_row["activity_raw_kind"],
                "tool_name": state_row["activity_tool"],
            }
        )
        if live_status is not None:
            entry["live_status"] = live_status
            if state_row["activity_observed_at"] is not None:
                entry["live_observed_at"] = _encode_datetime(state_row["activity_observed_at"])
            if valid_until is not None:
                entry["live_valid_until"] = _encode_datetime(valid_until)
            if tool_name is not None:
                entry["live_current_tool"] = tool_name
            else:
                entry.pop("live_current_tool", None)
            if step_label is not None:
                entry["live_step_label"] = step_label
            else:
                entry.pop("live_step_label", None)

    # A worker with no live runtime signal of its own (an Antigravity worker
    # runs inside its parent's process) still says in its transcript whether
    # it has finished. Unfinished is running only while its transcript is
    # still moving: `finished` has no clock of its own, so a worker that died
    # mid-step would otherwise read as running forever.
    unfinished = [sid for sid, entry in stats.items() if "live_status" not in entry and entry.get("finished") is False]
    if unfinished:
        storage = StorageSession.__table__
        horizon = now - _UNFINISHED_SUBAGENT_RUNNING_WINDOW
        for sid, last_activity_at in connection.execute(
            select(storage.c.session_id, storage.c.last_activity_at).where(storage.c.session_id.in_(unfinished))
        ).all():
            last_activity = _as_aware_utc(last_activity_at) if last_activity_at is not None else None
            if last_activity is not None and last_activity > horizon:
                stats[str(sid)]["live_status"] = "running"
                stats[str(sid)]["live_observed_at"] = _encode_datetime(last_activity)
                stats[str(sid)]["live_valid_until"] = _encode_datetime(last_activity + _UNFINISHED_SUBAGENT_RUNNING_WINDOW)

    out: dict[str, dict[str, Any]] = {}
    for sid, entry in stats.items():
        context_tokens = entry.get("context_tokens")
        model = entry.get("model")
        context_window = entry.get("context_window")
        if context_window is None and (model or isinstance(context_tokens, int)):
            context_window = infer_context_window(None, model, context_tokens)
        out[sid] = {
            "metadata": entry["metadata"],
            "agent_type": entry.get("agent_type"),
            "description": entry.get("description"),
            "model": model,
            "is_fork": entry.get("is_fork"),
            "parent_agent_id": entry.get("parent_agent_id"),
            "spawn_depth": entry.get("spawn_depth"),
            "finished": entry.get("finished"),
            "live_status": entry.get("live_status"),
            "live_observed_at": entry.get("live_observed_at"),
            "live_valid_until": entry.get("live_valid_until"),
            "live_current_tool": entry.get("live_current_tool"),
            "live_step_label": entry.get("live_step_label"),
            "duration_ms": entry["duration_ms_sum"] if entry["has_duration"] else None,
            "input_tokens": entry.get("input_tokens") if entry["has_usage"] else None,
            "output_tokens": entry.get("output_tokens") if entry["has_usage"] else None,
            "total_tokens": entry.get("total_tokens") if entry["has_usage"] else None,
            "tokens": entry.get("tokens") if entry["has_usage"] else None,
            "context_tokens": context_tokens if entry["has_usage"] else None,
            "context_window": context_window,
        }
    return out


def _attach_delegation_children(connection, *, facts: list[dict[str, Any]], heads_by_session: Mapping[str, Any]) -> None:
    """Join named tasks to source-authored child lineage within this read snapshot."""
    requested: dict[str, set[str]] = {}
    native_requested: dict[tuple[str, str], str] = {}
    native_id_requested: dict[str, set[str]] = {}
    fallback_parent_ids: set[str] = set()
    by_session = {str(fact["catalog"]["session_id"]): fact for fact in facts}
    for session_id, fact in by_session.items():
        latest_run = fact.get("latest_run") or {}
        run_id = latest_run.get("id")
        catalog = fact.get("catalog") or {}
        readiness = fact.get("readiness") or {}
        is_console = (
            str(latest_run.get("launch_origin") or "") == "console_turn"
            or catalog.get("origin_kind") == "console"
            or readiness.get("execution_lifetime") == "one_shot"
            or catalog.get("launch_surface") in {"web", "ios", "api"}
        )
        session_heads = heads_by_session.get(session_id, [])
        has_delegation_head = any(head["family"] == "delegation" for head in session_heads)
        if catalog.get("ended_at") is None and not has_delegation_head:
            fallback_parent_ids.add(session_id)
        if not run_id:
            continue
        # Console processes outlive individual runs between background-task wakes;
        # delegation still binds to the latest run during those gaps.
        if latest_run.get("ended_at") is not None and not is_console:
            continue
        for head in session_heads:
            if head["family"] not in {"delegation", "delegation_lifecycle"}:
                continue
            raw_value = head.get("value")
            value = raw_value if isinstance(raw_value, Mapping) else json.loads(head["value_json"])
            if value.get("run_id") != str(run_id):
                continue
            items = (
                [*(value.get("items") or []), *(value.get("recent_items") or [])] if head["family"] == "delegation" else [value.get("item")]
            )
            for item in items or []:
                if not isinstance(item, Mapping):
                    continue
                tool_id = item.get("parent_tool_call_id")
                if item.get("kind") in {"subagent", "agent", "teammate", "workflow", "other"} and isinstance(tool_id, str) and tool_id:
                    requested.setdefault(session_id, set()).add(tool_id)
                native_id = item.get("native_child_id")
                native_path = item.get("native_child_source_path")
                if (
                    item.get("kind") in {"subagent", "agent", "teammate", "workflow"}
                    and isinstance(native_id, str)
                    and native_id
                    and isinstance(native_path, str)
                ):
                    for opaque_id in _opaque_source_ids_for_path(native_path):
                        native_requested[(session_id, opaque_id)] = f"native:{native_id}"
                elif item.get("kind") in {"subagent", "agent", "teammate", "workflow", "other"}:
                    for candidate_key in (native_id, item.get("id")):
                        if isinstance(candidate_key, str) and candidate_key.strip():
                            native_id_requested.setdefault(session_id, set()).add(candidate_key.strip())
    _attach_native_delegation_children(connection, by_session=by_session, requested=native_requested)
    parent_ids_to_walk = list(set(requested) | set(native_id_requested) | fallback_parent_ids)
    fallback_candidates_by_root: dict[str, list[dict[str, Any]]] = {}
    if parent_ids_to_walk:
        child = StorageSession.__table__
        parent = child.alias("delegation_parent")
        rendered = (child.c.render_state == "ready") & child.c.current_render_generation.is_not(None)
        parent_scope_rows = (
            connection.execute(
                select(
                    parent.c.session_id,
                    parent.c.owner_id,
                    parent.c.provider,
                    parent.c.machine_id,
                ).where(parent.c.session_id.in_(parent_ids_to_walk))
            )
            .mappings()
            .all()
        )
        parent_scope = {str(r["session_id"]): r for r in parent_scope_rows}
        descendants_by_root: dict[str, list[tuple[int, Mapping[str, Any]]]] = {sid: [] for sid in parent_scope}
        frontier_to_root: dict[str, str] = {sid: sid for sid in parent_scope}
        visited_sessions: set[str] = set(parent_scope)
        explicit_roots = set(requested) | set(native_id_requested)
        for depth_index in range(6):
            if not frontier_to_root:
                break
            frontier_ids = list(frontier_to_root)
            fallback_only_frontier = all(frontier_to_root[fid] not in explicit_roots for fid in frontier_ids)
            where_clauses = [
                child.c.subagent_parent_session_id.in_(frontier_ids),
                child.c.raw_state != "retired",
                child.c.render_state != "retired",
                child.c.is_subagent == 1,
            ]
            # For sessions without a delegation head (fallback scan only), skip
            # already-ended historical children in SQL so busy parents never pull
            # hundreds of closed subagents on every read.
            if fallback_only_frontier:
                where_clauses.append(child.c.ended_at.is_(None))
            rows = (
                connection.execute(
                    select(
                        child.c.subagent_parent_session_id,
                        child.c.subagent_parent_tool_call_id,
                        child.c.session_id,
                        child.c.owner_id,
                        child.c.provider,
                        child.c.machine_id,
                        child.c.provider_session_id,
                        child.c.summary_title,
                        child.c.started_at,
                        child.c.last_activity_at,
                        child.c.ended_at,
                        case((rendered, child.c.user_messages), else_=None).label("user_messages"),
                        case((rendered, child.c.assistant_messages), else_=None).label("assistant_messages"),
                        case((rendered, child.c.tool_calls), else_=None).label("tool_calls"),
                    ).where(*where_clauses)
                )
                .mappings()
                .all()
            )
            next_frontier: dict[str, str] = {}
            for row in rows:
                cid = str(row["session_id"])
                if cid in visited_sessions:
                    continue
                direct_parent = str(row["subagent_parent_session_id"])
                root_id = frontier_to_root.get(direct_parent)
                if root_id is None:
                    continue
                scope = parent_scope.get(root_id)
                if scope is None:
                    continue
                if (
                    str(row["owner_id"]) != str(scope["owner_id"])
                    or str(row["provider"]) != str(scope["provider"])
                    or str(row["machine_id"]) != str(scope["machine_id"])
                ):
                    continue
                visited_sessions.add(cid)
                descendants_by_root[root_id].append((depth_index + 1, row))
                next_frontier[cid] = root_id
            frontier_to_root = next_frontier

        all_child_ids = [str(row["session_id"]) for rows_list in descendants_by_root.values() for _, row in rows_list]
        aliases_by_child: dict[str, set[str]] = {}
        if all_child_ids and native_id_requested:
            alias = LiveSessionThreadAlias.__table__
            thread = LiveSessionThread.__table__
            for arow in connection.execute(
                select(thread.c.session_id, alias.c.alias_value)
                .select_from(alias.join(thread, thread.c.id == alias.c.thread_id))
                .where(
                    thread.c.session_id.in_(all_child_ids),
                    alias.c.alias_kind == "provider_session_id",
                )
            ).mappings():
                aliases_by_child.setdefault(str(arow["session_id"]), set()).update(_subagent_native_variants(arow["alias_value"]))

        ambiguous: set[tuple[str, str]] = set()
        for root_id, rows_list in descendants_by_root.items():
            req_tools = requested.get(root_id, set())
            req_native = native_id_requested.get(root_id, set())
            is_fallback_root = root_id in fallback_parent_ids
            children = by_session[root_id].setdefault("delegation_children", {}) if (req_tools or req_native) else None
            for spawn_depth, row in rows_list:
                cid = str(row["session_id"])
                child_payload = {
                    "session_id": cid,
                    "summary_title": str(row["summary_title"]).strip() if row["summary_title"] else None,
                    "started_at": _encode_datetime(row["started_at"]),
                    "last_activity_at": _encode_datetime(row["last_activity_at"]),
                    "ended_at": _encode_datetime(row["ended_at"]),
                    "user_messages": int(row["user_messages"]) if row["user_messages"] is not None else None,
                    "assistant_messages": int(row["assistant_messages"]) if row["assistant_messages"] is not None else None,
                    "tool_calls": int(row["tool_calls"]) if row["tool_calls"] is not None else None,
                }
                if is_fallback_root and row["ended_at"] is None:
                    fallback_entry = dict(child_payload)
                    direct_parent = str(row["subagent_parent_session_id"] or "")
                    if direct_parent and direct_parent != root_id:
                        fallback_entry["parent_agent_id"] = direct_parent
                    fallback_entry["spawn_depth"] = spawn_depth
                    fallback_candidates_by_root.setdefault(root_id, []).append(fallback_entry)
                if children is None:
                    continue
                tool_id = str(row["subagent_parent_tool_call_id"] or "").strip()
                if tool_id and tool_id in req_tools:
                    coordinate = (root_id, tool_id)
                    if tool_id in children or coordinate in ambiguous:
                        children.pop(tool_id, None)
                        ambiguous.add(coordinate)
                    else:
                        children[tool_id] = dict(child_payload)
                if req_native:
                    child_variants = _subagent_native_variants(row["provider_session_id"]) | aliases_by_child.get(cid, set())
                    for match_key in child_variants & req_native:
                        native_key = f"native:{match_key}"
                        coordinate = (root_id, native_key)
                        if coordinate in ambiguous:
                            continue
                        existing = children.get(native_key)
                        if existing is not None:
                            if existing["session_id"] != cid:
                                children.pop(native_key, None)
                                ambiguous.add(coordinate)
                            continue
                        children[native_key] = dict(child_payload)

    enrich_ids: list[str] = []
    seen_enrich: set[str] = set()
    for fact in facts:
        for entry in (fact.get("delegation_children") or {}).values():
            cid = str(entry.get("session_id") or "")
            if cid and cid not in seen_enrich:
                seen_enrich.add(cid)
                enrich_ids.append(cid)
    for entries in fallback_candidates_by_root.values():
        for entry in entries:
            cid = str(entry.get("session_id") or "")
            if cid and cid not in seen_enrich:
                seen_enrich.add(cid)
                enrich_ids.append(cid)
    if enrich_ids:
        now = datetime.now(UTC)
        enriched_map = _enrich_subagent_child_stats(connection, child_ids=enrich_ids, now=now)
        enrichment_keys = (
            "agent_type",
            "description",
            "model",
            "is_fork",
            "parent_agent_id",
            "spawn_depth",
            "finished",
            "live_status",
            "live_observed_at",
            "live_valid_until",
            "live_current_tool",
            "live_step_label",
            "tokens",
            "context_tokens",
            "context_window",
            "duration_ms",
        )
        for fact in facts:
            for entry in (fact.get("delegation_children") or {}).values():
                cid = str(entry.get("session_id") or "")
                extra = enriched_map.get(cid)
                if not extra:
                    continue
                for key in enrichment_keys:
                    if extra.get(key) is not None:
                        entry[key] = extra[key]
                if entry.get("duration_ms") is None:
                    started_dt = _parse_iso_utc(entry.get("started_at"))
                    ended_dt = _parse_iso_utc(entry.get("ended_at"))
                    if started_dt is not None and ended_dt is not None:
                        delta_ms = int(round((ended_dt - started_dt).total_seconds() * 1000))
                        if delta_ms >= 0:
                            entry["duration_ms"] = delta_ms
        for root_id, entries in fallback_candidates_by_root.items():
            active_children: list[dict[str, Any]] = []
            for entry in entries:
                cid = str(entry.get("session_id") or "")
                extra = enriched_map.get(cid)
                if not extra:
                    continue
                if extra.get("finished") is True:
                    continue
                if extra.get("live_status") not in {"running", "waiting"}:
                    continue
                for key in enrichment_keys:
                    if extra.get(key) is not None:
                        if key in {"parent_agent_id", "spawn_depth"} and entry.get(key) is not None:
                            continue
                        entry[key] = extra[key]
                active_children.append(entry)
            if active_children:
                by_session[root_id]["active_child_sessions"] = active_children


def _attach_native_delegation_children(connection, *, by_session: Mapping[str, Any], requested: Mapping[tuple[str, str], str]) -> None:
    """Resolve exact OMP task artifacts, never reusable job handles."""
    if not requested:
        return
    child = StorageSession.__table__
    parent = child.alias("native_delegation_parent")
    raw = LiveRawObject.__table__
    rendered = (child.c.render_state == "ready") & child.c.current_render_generation.is_not(None)
    rows = connection.execute(
        select(
            child.c.subagent_parent_session_id,
            raw.c.opaque_source_id,
            child.c.session_id,
            child.c.started_at,
            child.c.last_activity_at,
            case((rendered, child.c.user_messages), else_=None).label("user_messages"),
            case((rendered, child.c.assistant_messages), else_=None).label("assistant_messages"),
            case((rendered, child.c.tool_calls), else_=None).label("tool_calls"),
        )
        .select_from(
            child.join(parent, parent.c.session_id == child.c.subagent_parent_session_id).join(raw, raw.c.session_id == child.c.session_id)
        )
        .where(
            child.c.subagent_parent_session_id.in_({key[0] for key in requested}),
            raw.c.opaque_source_id.in_({key[1] for key in requested}),
            child.c.owner_id == parent.c.owner_id,
            child.c.provider == parent.c.provider,
            child.c.provider == "omp",
            raw.c.provider == "omp",
            child.c.machine_id == parent.c.machine_id,
            child.c.is_subagent == 1,
            child.c.raw_state != "retired",
            child.c.render_state != "retired",
        )
        .distinct()
    ).mappings()
    ambiguous: set[tuple[str, str]] = set()
    for row in rows:
        session_id = str(row["subagent_parent_session_id"])
        key = requested.get((session_id, str(row["opaque_source_id"])))
        if key is None:
            continue
        children = by_session[session_id].setdefault("delegation_children", {})
        coordinate = (session_id, key)
        if coordinate in ambiguous:
            continue
        existing = children.get(key)
        if existing is not None:
            if existing["session_id"] != str(row["session_id"]):
                children.pop(key)
                ambiguous.add(coordinate)
            continue
        children[key] = {
            "session_id": str(row["session_id"]),
            "started_at": _encode_datetime(row["started_at"]),
            "last_activity_at": _encode_datetime(row["last_activity_at"]),
            "user_messages": int(row["user_messages"]) if row["user_messages"] is not None else None,
            "assistant_messages": int(row["assistant_messages"]) if row["assistant_messages"] is not None else None,
            "tool_calls": int(row["tool_calls"]) if row["tool_calls"] is not None else None,
        }


def _copy_delegation_item_metadata(
    target: dict[str, Any],
    raw: Mapping[str, Any],
    fallback: Mapping[str, Any] | None = None,
) -> None:
    """Validate and copy optional subagent lineage/model fields."""

    def _pick(key: str) -> Any:
        val = raw.get(key)
        if val is None and isinstance(fallback, Mapping):
            return fallback.get(key)
        return val

    agent_type = _pick("agent_type") or _pick("agent_role") or _pick("subagent_type")
    if isinstance(agent_type, str) and agent_type.strip():
        target["agent_type"] = agent_type.strip()[:64]
    else:
        target.pop("agent_type", None)

    model = _pick("model")
    if isinstance(model, str) and model.strip():
        target["model"] = model.strip()[:128]
    else:
        target.pop("model", None)

    is_fork = _pick("is_fork")
    if isinstance(is_fork, bool):
        target["is_fork"] = is_fork
    else:
        target.pop("is_fork", None)

    parent_agent_id = _pick("parent_agent_id")
    if isinstance(parent_agent_id, str) and 0 < len(parent_agent_id.strip()) <= 256:
        target["parent_agent_id"] = parent_agent_id.strip()
    else:
        target.pop("parent_agent_id", None)

    spawn_depth = _pick("spawn_depth")
    if spawn_depth is None:
        spawn_depth = _pick("depth")
    if type(spawn_depth) is int and 0 <= spawn_depth <= 32:
        target["spawn_depth"] = spawn_depth
    else:
        target.pop("spawn_depth", None)


# Keep catalogd's import graph free of zerg.services / zerg.database; parity with
# session_state_contract.TERMINAL_DELEGATION_STATUSES is verified in tests.
TERMINAL_DELEGATION_STATUSES = frozenset(
    {"completed", "failed", "killed", "stopped", "cancelled", "canceled", "aborted", "timed_out", "expired", "done", "error"}
)


def _is_interim_task_notification(item: Mapping[str, Any]) -> bool:
    """True when a task notification is an interim pause rather than a terminal exit.

    Provider parser arms set ``interim=True`` structurally. The fallback check
    handles pre-existing Claude facts stored before the parser emitted the flag.
    """
    if item.get("interim") is True:
        return True
    summary = item.get("summary")
    if isinstance(summary, str) and summary.strip().lower().endswith("is waiting on its own background work"):
        return True
    note = item.get("note")
    if isinstance(note, str):
        lower = note.lower()
        if "stopped with background work of its own still running" in lower or "result below may be interim" in lower:
            return True
    return False


def _normalize_task_notification_terminal_status(raw_status: Any) -> str | None:
    """Return normalized terminal status or None for intermediate streaming notifications."""
    if not isinstance(raw_status, str):
        return None
    cleaned = raw_status.strip().lower()
    if cleaned not in TERMINAL_DELEGATION_STATUSES:
        return None
    if cleaned == "completed":
        return "completed"
    if cleaned in {"failed", "timed_out"}:
        return "failed"
    return "cancelled"


def _extract_terminal_task_notifications(
    provider_facts: Sequence[Mapping[str, Any]],
    *,
    default_at: datetime,
) -> list[tuple[str | None, str | None, str, str | None, datetime]]:
    entries: list[tuple[str | None, str | None, str, str | None, datetime]] = []
    for fact in provider_facts:
        if fact.get("kind") != "delegation.task_notification":
            continue
        payload = _delegation_payload(fact)
        if not isinstance(payload, Mapping):
            continue
        fact_at = _parse_iso_utc(fact.get("at")) or default_at
        candidates: list[Mapping[str, Any]] = [payload]
        additional = payload.get("additional_items")
        if isinstance(additional, list):
            candidates.extend(item for item in additional if isinstance(item, Mapping))
        for item in candidates:
            if _is_interim_task_notification(item):
                continue
            norm_status = _normalize_task_notification_terminal_status(item.get("status"))
            if norm_status is None:
                continue
            raw_task_id = item.get("task_id")
            task_id = raw_task_id.strip() if isinstance(raw_task_id, str) and raw_task_id.strip() else None
            raw_tool_use_id = item.get("tool_use_id")
            tool_use_id = raw_tool_use_id.strip() if isinstance(raw_tool_use_id, str) and raw_tool_use_id.strip() else None
            if not task_id and not tool_use_id:
                continue
            raw_summary = item.get("summary")
            summary = raw_summary.strip()[:512] if isinstance(raw_summary, str) and raw_summary.strip() else None
            entries.append((task_id, tool_use_id, norm_status, summary, fact_at))
    return entries


def _item_live_anchor(item: Mapping[str, Any]) -> datetime | None:
    """Newest timestamp at which this delegation item was observed live."""
    candidates: list[datetime] = []
    for key in ("last_live_observed_at", "registered_at", "first_observed_at"):
        parsed = _parse_iso_utc(item.get(key))
        if parsed is not None:
            candidates.append(parsed)
    progress = item.get("native_progress")
    if isinstance(progress, Mapping):
        progress_at = _parse_iso_utc(progress.get("observed_at"))
        if progress_at is not None:
            candidates.append(progress_at)
    return max(candidates) if candidates else None


def _delegation_active_summary(items: Sequence[Mapping[str, Any]]) -> tuple[int, dict[str, int]]:
    """Count non-internal, non-terminal active items and break down by kind."""
    count = 0
    kinds: dict[str, int] = {}
    for item in items:
        if item.get("internal") is True:
            continue
        status = str(item.get("status") or "").strip().lower()
        if status in TERMINAL_DELEGATION_STATUSES:
            continue
        count += 1
        kind = str(item.get("kind") or "")
        if kind:
            kinds[kind] = kinds.get(kind, 0) + 1
    return count, kinds


_DELEGATION_TERMINAL_CLOCK_SKEW = timedelta(seconds=5)


def _lookup_terminal_task_notification(
    item: Mapping[str, Any],
    *,
    by_task_id: Mapping[str, tuple[datetime, str, str | None]],
    by_tool_use_id: Mapping[str, tuple[datetime, str, str | None]],
) -> tuple[datetime, str, str | None] | None:
    hit: tuple[datetime, str, str | None] | None = None
    item_id = item.get("id")
    if isinstance(item_id, str) and item_id in by_task_id:
        hit = by_task_id[item_id]
    tool_call_id = item.get("parent_tool_call_id")
    if hit is None and isinstance(tool_call_id, str) and tool_call_id in by_tool_use_id:
        hit = by_tool_use_id[tool_call_id]
    if hit is None:
        return None
    notif_at = hit[0]
    # A transcript notification older than the item's latest live observation
    # cannot retire a currently running or resumed task.
    anchor = _item_live_anchor(item)
    if anchor is not None and notif_at < anchor - _DELEGATION_TERMINAL_CLOCK_SKEW:
        return None
    return hit


def _terminal_delegation_record(
    item: Mapping[str, Any],
    *,
    status: str,
    ended_at: datetime,
    fallback_description: str | None = None,
) -> dict[str, Any]:
    raw_desc = item.get("description")
    description = (
        raw_desc[:512] if isinstance(raw_desc, str) and raw_desc.strip() else (fallback_description[:512] if fallback_description else None)
    )
    record: dict[str, Any] = {
        "id": item["id"],
        "kind": item["kind"],
        "status": status,
        "description": description,
        "first_observed_at": item.get("first_observed_at") or ended_at.isoformat(),
        "ended_at": ended_at.isoformat(),
    }
    _copy_delegation_item_metadata(record, item)
    for key, bound in (
        ("parent_tool_call_id", 256),
        ("native_child_id", 256),
        ("native_child_source_path", 2048),
        ("registered_at", 128),
    ):
        value = item.get(key)
        if isinstance(value, str) and 0 < len(value) <= bound:
            record[key] = value
    if isinstance(item.get("native_progress"), Mapping):
        record["native_progress"] = dict(item["native_progress"])
    return record


def _merge_recent_delegation_items(*groups: Sequence[Mapping[str, Any]]) -> list[dict[str, Any]] | None:
    merged: list[dict[str, Any]] = []
    seen_ids: set[str] = set()
    # Keep newest occurrence when the same id appears in multiple groups.
    for group in reversed(groups):
        for raw in reversed(group):
            if not isinstance(raw, Mapping):
                continue
            item_id = raw.get("id")
            if not isinstance(item_id, str) or not item_id or item_id in seen_ids:
                continue
            seen_ids.add(item_id)
            merged.append(dict(raw))
    merged.reverse()
    if not merged:
        return None
    return merged[-_DELEGATION_COUNT_LIMIT:]


def _recent_terminal_task_notifications(
    connection: Connection,
    *,
    session_id: str,
    since: datetime,
    limit: int = 64,
) -> tuple[dict[str, tuple[datetime, str, str | None]], dict[str, tuple[datetime, str, str | None]]]:
    """Load non-interim terminal task-notifications at or after ``since`` for out-of-order snapshots."""
    fact_table = SessionProviderFact.__table__
    rows = (
        connection.execute(
            select(
                fact_table.c.kind,
                fact_table.c.at,
                fact_table.c.payload_json,
            )
            .where(
                fact_table.c.session_id == session_id,
                fact_table.c.kind == "delegation.task_notification",
                fact_table.c.at >= since.astimezone(UTC).replace(tzinfo=None),
            )
            .order_by(fact_table.c.at.desc(), fact_table.c.id.desc())
            .limit(limit)
        )
        .mappings()
        .all()
    )
    if not rows:
        return {}, {}
    raw_facts: list[dict[str, Any]] = []
    for row in rows:
        payload = _decode_json_object(row["payload_json"])
        if isinstance(payload, dict):
            raw_facts.append({"kind": "delegation.task_notification", "at": row["at"], "payload": payload})
    entries = _extract_terminal_task_notifications(raw_facts, default_at=since)
    by_task_id: dict[str, tuple[datetime, str, str | None]] = {}
    by_tool_use_id: dict[str, tuple[datetime, str, str | None]] = {}
    for task_id, tool_use_id, status, summary, fact_at in entries:
        if task_id and (task_id not in by_task_id or fact_at > by_task_id[task_id][0]):
            by_task_id[task_id] = (fact_at, status, summary)
        if tool_use_id and (tool_use_id not in by_tool_use_id or fact_at > by_tool_use_id[tool_use_id][0]):
            by_tool_use_id[tool_use_id] = (fact_at, status, summary)
    return by_task_id, by_tool_use_id


def _reconcile_delegation_from_task_notifications(
    connection: Connection,
    *,
    session_id: str,
    provider_facts: Sequence[Mapping[str, Any]],
    commit_seq: int | None,
    now: datetime,
) -> int:
    """Retire active delegation items whose transcript carries a terminal task-notification."""
    entries = _extract_terminal_task_notifications(provider_facts, default_at=now)
    if not entries:
        return 0
    by_task_id: dict[str, tuple[datetime, str, str | None]] = {}
    by_tool_use_id: dict[str, tuple[datetime, str, str | None]] = {}
    for task_id, tool_use_id, status, summary, fact_at in entries:
        if task_id and (task_id not in by_task_id or fact_at > by_task_id[task_id][0]):
            by_task_id[task_id] = (fact_at, status, summary)
        if tool_use_id and (tool_use_id not in by_tool_use_id or fact_at > by_tool_use_id[tool_use_id][0]):
            by_tool_use_id[tool_use_id] = (fact_at, status, summary)

    state_table = LiveSessionState.__table__
    state_row = (
        connection.execute(
            select(state_table.c.delegation_run_id, state_table.c.delegation_sources_json).where(state_table.c.session_id == session_id)
        )
        .mappings()
        .first()
    )
    if state_row is None or not state_row["delegation_sources_json"] or not state_row["delegation_run_id"]:
        return 0
    delegation_run_id = str(state_row["delegation_run_id"])
    try:
        clips_map = json.loads(state_row["delegation_sources_json"])
    except (TypeError, ValueError, json.JSONDecodeError):
        return 0
    if not isinstance(clips_map, dict) or not clips_map:
        return 0

    reducer_facts: list[ReducerFact] = []
    for source_name, prior in clips_map.items():
        if not isinstance(prior, dict) or not isinstance(prior.get("items"), list) or not prior["items"]:
            continue
        remaining_items: list[dict[str, Any]] = []
        retired_records: list[dict[str, Any]] = []
        matched_ats: list[datetime] = []
        for raw in prior["items"]:
            if not isinstance(raw, Mapping):
                continue
            hit = _lookup_terminal_task_notification(raw, by_task_id=by_task_id, by_tool_use_id=by_tool_use_id)
            if hit is None:
                remaining_items.append(dict(raw))
                continue
            notif_at, norm_status, summary = hit
            matched_ats.append(notif_at)
            retired_records.append(
                _terminal_delegation_record(
                    raw,
                    status=norm_status,
                    ended_at=notif_at,
                    fallback_description=summary,
                )
            )
        if not retired_records:
            continue

        prior_observed = _parse_iso_utc(prior.get("observed_at")) or now
        next_observed = max([prior_observed, *matched_ats])
        if next_observed <= prior_observed:
            next_observed = prior_observed + timedelta(microseconds=1)
        prior_valid_until = _parse_iso_utc(prior.get("valid_until"))
        fresh_valid_until = next_observed + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
        next_valid_until = max(prior_valid_until, fresh_valid_until) if prior_valid_until is not None else fresh_valid_until

        active_count, kinds = _delegation_active_summary(remaining_items)
        prior_recent = [dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping)]
        recent_items = _merge_recent_delegation_items(prior_recent, retired_records)

        next_value = {
            **{k: v for k, v in prior.items() if k not in {"received_at", "evidence_hash"}},
            "count": active_count,
            "kinds": kinds,
            "items": remaining_items,
            "recent_items": recent_items,
            "observed_at": next_observed.isoformat(),
            "valid_until": next_valid_until.isoformat(),
        }
        if len(canonical_value_json(next_value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            continue
        subject_key = f"run:{delegation_run_id}"
        evidence_hash = canonical_evidence_hash(next_value)
        dedupe_key = hashlib.sha256(f"task-notif:{session_id}:{subject_key}:{source_name}:{evidence_hash}".encode()).hexdigest()
        reducer_facts.append(
            ReducerFact(
                family="delegation",
                subject_key=subject_key,
                source=str(source_name),
                source_epoch=delegation_run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=evidence_hash,
                value=next_value,
                observed_at=next_observed,
                session_id=session_id,
                valid_until=next_valid_until,
                raw_locator=f"provider_fact:delegation.task_notification:{session_id}"[:1024],
            )
        )
    if not reducer_facts:
        return 0
    effective_commit_seq = int(commit_seq) if commit_seq is not None else _advance_commit_seq(connection, now)
    written = apply_state_from_facts(
        connection,
        reducer_facts,
        received_at=now,
        commit_seq=effective_commit_seq,
    )
    return written.delegation_writes


def _runtime_delegation_facts(connection, *, events: list[Any]) -> list[ReducerFact]:
    """Reduce registry observations independently of the parent's activity clock."""
    from zerg.services.session_state_contract import SessionDelegationProgress
    from zerg.services.session_state_contract import SessionDelegationTaskResponse

    run_table = LiveSessionRun.__table__
    thread_table = LiveSessionThread.__table__
    state_table = LiveSessionState.__table__
    state_cache: dict[str, dict[str, Any] | None] = {}

    def _load_session_state(sid: str) -> dict[str, Any] | None:
        if sid not in state_cache:
            row = (
                connection.execute(
                    select(
                        state_table.c.delegation_run_id,
                        state_table.c.delegation_sources_json,
                        state_table.c.delegation_edges_json,
                    ).where(state_table.c.session_id == sid)
                )
                .mappings()
                .first()
            )
            state_cache[sid] = dict(row) if row is not None else None
        return state_cache[sid]

    facts: list[ReducerFact] = []
    prior_by_run: dict[tuple[str, str], dict[str, Any]] = {}
    removed_lifecycle_agents: dict[tuple[str, str, str], datetime | None] = {}
    lifecycle_by_agent: dict[tuple[str, str, str], dict[str, Any]] = {}

    def _normalize_delegation_item(
        raw: Mapping[str, Any],
        *,
        occurred_at: datetime,
        previous_items: Mapping[str, Mapping[str, Any]],
        allowed_kinds: frozenset[str] | None = None,
    ) -> dict[str, Any] | None:
        task_id, kind, task_status = raw.get("id"), raw.get("kind"), raw.get("status")
        if (
            not isinstance(task_id, str)
            or not task_id.strip()
            or len(task_id) > 256
            or not isinstance(kind, str)
            or not kind.strip()
            or len(kind) > 32
            or not isinstance(task_status, str)
            or not task_status.strip()
            or len(task_status) > 32
        ):
            return None
        if allowed_kinds is not None and kind not in allowed_kinds:
            return None
        previous_item = previous_items.get(task_id, {})
        registered_at = raw.get("registered_at")
        if registered_at != previous_item.get("registered_at") and registered_at is not None:
            previous_item = {}
        prev_live_at = _parse_iso_utc(previous_item.get("last_live_observed_at"))
        live_at = max(prev_live_at, occurred_at) if prev_live_at is not None else occurred_at
        item: dict[str, Any] = {
            "id": task_id,
            "kind": kind,
            "status": task_status,
            "description": raw["description"][:512] if isinstance(raw.get("description"), str) else None,
            "first_observed_at": previous_item.get("first_observed_at") or occurred_at.isoformat(),
            "last_live_observed_at": live_at.isoformat(),
        }
        if raw.get("internal") is True or (raw.get("internal") is None and previous_item.get("internal") is True):
            item["internal"] = True
        _copy_delegation_item_metadata(item, raw, previous_item)
        tool_call_id = raw.get("parent_tool_call_id") or previous_item.get("parent_tool_call_id")
        if isinstance(tool_call_id, str) and 0 < len(tool_call_id) <= 256:
            item["parent_tool_call_id"] = tool_call_id
        native_child_id = raw.get("native_child_id")
        if isinstance(native_child_id, str) and 0 < len(native_child_id) <= 256:
            item["native_child_id"] = native_child_id
        native_child_source_path = raw.get("native_child_source_path")
        if isinstance(native_child_source_path, str) and 0 < len(native_child_source_path) <= 2048:
            item["native_child_source_path"] = native_child_source_path
        if isinstance(registered_at, str):
            item["registered_at"] = registered_at
        # When the producer saw the work start (a command it backgrounded), as
        # opposed to when this registry first listed it.
        started_at = _parse_iso_utc(raw.get("started_at")) or _parse_iso_utc(previous_item.get("started_at"))
        if started_at is not None:
            item["started_at"] = started_at.isoformat()
        progress = raw.get("native_progress")
        if isinstance(progress, Mapping):
            item["native_progress"] = SessionDelegationProgress.model_validate(progress).model_dump(mode="json", exclude_none=True)
        elif previous_item.get("native_progress") is not None:
            item["native_progress"] = previous_item["native_progress"]
        return item

    def _append_delegation_head_fact(
        *,
        coordinate: tuple[str, str],
        value: dict[str, Any],
        raw_source: str,
        run_id: str,
        session_id: str,
        occurred_at: datetime,
        valid_until: datetime,
        dedupe_key: str,
        raw_locator: str,
    ) -> None:
        nonlocal facts
        if len(canonical_value_json(value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            return
        prior_by_run[coordinate] = value
        facts = [
            existing
            for existing in facts
            if not (
                existing.family == "delegation"
                and existing.subject_key == f"run:{run_id}"
                and existing.source == raw_source
                and existing.source_epoch == run_id
            )
        ]
        facts.append(
            ReducerFact(
                family="delegation",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=valid_until,
                raw_locator=raw_locator[:1024],
            )
        )

    # One source observation may report a registry and an exact child edge.
    # Reduce both independently, with the edge following its own snapshot.
    for event, lane in (
        (event, lane)
        for event in sorted(events, key=lambda item: item.occurred_at)
        for lane in ("delegation", "delegation_update")
        if isinstance((event.payload or {}).get(lane), Mapping)
    ):
        if event.kind not in {"phase_signal", "delegation_signal"} or event.session_id is None or event.run_id is None:
            continue
        snapshot = (event.payload or {}).get("delegation") if lane == "delegation" else None
        update = (event.payload or {}).get("delegation_update") if lane == "delegation_update" else None
        session_id, run_id = str(event.session_id), str(event.run_id)
        bound = connection.execute(
            select(run_table.c.id)
            .select_from(run_table.join(thread_table, thread_table.c.id == run_table.c.thread_id))
            .where(run_table.c.id == run_id, thread_table.c.session_id == session_id)
        ).scalar_one_or_none()
        if bound is None:
            continue
        raw_observed = (snapshot if isinstance(snapshot, Mapping) else update).get("observed_at")
        try:
            occurred_at = _as_aware_utc(
                datetime.fromisoformat(raw_observed.replace("Z", "+00:00"))
                if isinstance(raw_observed, str)
                else raw_observed
                if isinstance(raw_observed, datetime)
                else event.occurred_at
            )
        except ValueError:
            continue
        if occurred_at is None or occurred_at > _as_aware_utc(event.occurred_at):
            continue
        raw_source = str(event.source or "runtime_event").strip() or "runtime_event"
        coordinate = (raw_source, run_id)
        if coordinate not in prior_by_run:
            state_row = _load_session_state(session_id)
            prior_clip: dict[str, Any] = {}
            if state_row is not None and state_row["delegation_run_id"] == run_id and state_row["delegation_sources_json"]:
                try:
                    clips_map = json.loads(state_row["delegation_sources_json"])
                except (TypeError, ValueError, json.JSONDecodeError):
                    clips_map = {}
                if isinstance(clips_map, dict) and isinstance(clips_map.get(raw_source), dict):
                    prior_clip = dict(clips_map[raw_source])
            prior_by_run[coordinate] = prior_clip
        prior = prior_by_run[coordinate]
        if not isinstance(snapshot, Mapping):
            if str(event.provider) != "claude":
                continue
            raw_item = update.get("item")
            operation = update.get("operation")
            source_event = update.get("source_event")
            if source_event == "ClaudeModState" and operation == "sync_agents":
                raw_agent_items = update.get("items")
                if not isinstance(raw_agent_items, list) or len(raw_agent_items) > _DELEGATION_COUNT_LIMIT:
                    continue
                prior_observed = _parse_iso_utc(prior.get("observed_at"))
                if prior_observed is not None and occurred_at < prior_observed:
                    continue
                if prior_observed is not None and occurred_at == prior_observed:
                    occurred_at = prior_observed + timedelta(microseconds=1)
                previous_items = {
                    item["id"]: item for item in prior.get("items", []) or [] if isinstance(item, dict) and isinstance(item.get("id"), str)
                }
                incoming_agents: list[dict[str, Any]] = []
                retired_agents: list[dict[str, Any]] = []
                seen_ids: set[str] = set()
                invalid_sync = False
                for raw in raw_agent_items:
                    if not isinstance(raw, Mapping):
                        invalid_sync = True
                        break
                    try:
                        item = _normalize_delegation_item(
                            raw,
                            occurred_at=occurred_at,
                            previous_items=previous_items,
                            allowed_kinds=frozenset({"subagent", "teammate"}),
                        )
                    except ValueError:
                        invalid_sync = True
                        break
                    if item is None:
                        invalid_sync = True
                        break
                    if item["id"] in seen_ids:
                        continue
                    seen_ids.add(item["id"])
                    incoming_agents.append(item)
                if invalid_sync:
                    continue
                prior_items = [dict(it) for it in (prior.get("items") or []) if isinstance(it, Mapping)]
                # Per-item freshness: sync_agents only observes agents, so non-agent items
                # carried forward from an older complete registry must expire on their own
                # clock instead of having their life extended forever by agent ticks.
                item_expiry_cutoff = occurred_at - timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                preserved_non_agents: list[dict[str, Any]] = []
                for it in prior_items:
                    if it.get("kind") in {"subagent", "teammate"}:
                        continue
                    item_live = _parse_iso_utc(it.get("last_live_observed_at")) or _parse_iso_utc(it.get("first_observed_at"))
                    if item_live is not None and item_live < item_expiry_cutoff:
                        continue
                    preserved_non_agents.append(it)
                prior_agents = [it for it in prior_items if it.get("kind") in {"subagent", "teammate"}]
                for pa in prior_agents:
                    pa_id = pa.get("id")
                    if not isinstance(pa_id, str) or pa_id in seen_ids:
                        continue
                    reg_or_first = _parse_iso_utc(pa.get("registered_at")) or _parse_iso_utc(pa.get("first_observed_at"))
                    if reg_or_first is not None and reg_or_first > occurred_at:
                        incoming_agents.append(pa)
                    else:
                        retired_agents.append(_terminal_delegation_record(pa, status="completed", ended_at=occurred_at))
                merged_items = preserved_non_agents + incoming_agents
                if not merged_items and not prior_items and not retired_agents:
                    continue
                # Reversible retirement: any id reported active again leaves recent_items.
                active_ids = {it["id"] for it in merged_items if isinstance(it.get("id"), str)}
                prior_recent = [
                    dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping) and it.get("id") not in active_ids
                ]
                recent_items = _merge_recent_delegation_items(prior_recent, retired_agents)
                active_count, kinds = _delegation_active_summary(merged_items)
                fresh_valid_until = occurred_at + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                prior_valid_until = _parse_iso_utc(prior.get("valid_until"))
                valid_until = (
                    max(prior_valid_until, fresh_valid_until) if active_count > 0 and prior_valid_until is not None else fresh_valid_until
                )
                value = {
                    "authority_class": "provider_runtime",
                    "provider": str(event.provider),
                    "session_id": session_id,
                    "run_id": run_id,
                    "count": active_count,
                    "kinds": kinds,
                    "items": merged_items,
                    "recent_items": recent_items,
                    "source": raw_source,
                    "observed_at": occurred_at.isoformat(),
                    "valid_until": valid_until.isoformat(),
                }
                _append_delegation_head_fact(
                    coordinate=coordinate,
                    value=value,
                    raw_source=raw_source,
                    run_id=run_id,
                    session_id=session_id,
                    occurred_at=occurred_at,
                    valid_until=valid_until,
                    dedupe_key=hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest(),
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}",
                )
                continue
            if source_event in {"TaskCreated", "TaskCompleted"}:
                if (
                    not isinstance(raw_item, Mapping)
                    or not isinstance(raw_item.get("id"), str)
                    or not 0 < len(raw_item["id"].strip()) <= 256
                    or not isinstance(raw_item.get("kind"), str)
                    or not 0 < len(raw_item["kind"].strip()) <= 32
                    or not isinstance(raw_item.get("status"), str)
                    or not 0 < len(raw_item["status"].strip()) <= 32
                ):
                    continue
                if source_event == "TaskCreated" and (
                    operation != "observe" or update.get("membership") not in {"upsert", "existing_exact_link_only"}
                ):
                    continue
                if source_event == "TaskCompleted" and operation != "remove":
                    continue
                prior_observed = _parse_iso_utc(prior.get("observed_at"))
                if prior_observed is not None and occurred_at < prior_observed:
                    continue
                if prior_observed is not None and occurred_at == prior_observed:
                    occurred_at = prior_observed + timedelta(microseconds=1)
                task_id = raw_item["id"].strip()
                kind = raw_item["kind"].strip()
                task_status = raw_item["status"].strip()
                current_items = [dict(it) for it in (prior.get("items") or []) if isinstance(it, Mapping)]
                recent_items = [dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping)]
                if source_event == "TaskCreated":
                    existing_idx = next((idx for idx, it in enumerate(current_items) if it.get("id") == task_id), None)
                    prev_item = current_items[existing_idx] if existing_idx is not None else {}
                    description = (
                        raw_item["description"][:512] if isinstance(raw_item.get("description"), str) else prev_item.get("description")
                    )
                    upserted = {
                        "id": task_id,
                        "kind": kind,
                        "status": task_status,
                        "description": description,
                        "first_observed_at": prev_item.get("first_observed_at") or occurred_at.isoformat(),
                        "last_live_observed_at": occurred_at.isoformat(),
                    }
                    if raw_item.get("internal") is True or (raw_item.get("internal") is None and prev_item.get("internal") is True):
                        upserted["internal"] = True
                    _copy_delegation_item_metadata(upserted, raw_item, prev_item)
                    recent_items = [it for it in recent_items if it.get("id") != task_id]
                    if existing_idx is not None:
                        current_items[existing_idx] = upserted
                    elif len(current_items) < _DELEGATION_COUNT_LIMIT:
                        current_items.append(upserted)
                else:
                    matched_idx = next((idx for idx, it in enumerate(current_items) if it.get("id") == task_id), None)
                    prev_item = current_items.pop(matched_idx) if matched_idx is not None else {}
                    description = (
                        raw_item["description"][:512] if isinstance(raw_item.get("description"), str) else prev_item.get("description")
                    )
                    terminal = {
                        "id": task_id,
                        "kind": prev_item.get("kind") or kind,
                        "status": "completed",
                        "description": description,
                        "first_observed_at": prev_item.get("first_observed_at") or occurred_at.isoformat(),
                        "ended_at": occurred_at.isoformat(),
                    }
                    if raw_item.get("internal") is True or (raw_item.get("internal") is None and prev_item.get("internal") is True):
                        terminal["internal"] = True
                    _copy_delegation_item_metadata(terminal, raw_item, prev_item)
                    recent_items = [it for it in recent_items if it.get("id") != task_id]
                    recent_items.append(terminal)
                    recent_items = recent_items[-_DELEGATION_COUNT_LIMIT:]
                active_count, kinds = _delegation_active_summary(current_items)
                valid_until = occurred_at + timedelta(milliseconds=_DELEGATION_DEFAULT_FRESHNESS_MS)
                value = {
                    "authority_class": "provider_runtime",
                    "provider": str(event.provider),
                    "session_id": session_id,
                    "run_id": run_id,
                    "count": active_count,
                    "kinds": kinds,
                    "items": current_items,
                    "recent_items": recent_items or None,
                    "source": raw_source,
                    "observed_at": occurred_at.isoformat(),
                    "valid_until": valid_until.isoformat(),
                }
                _append_delegation_head_fact(
                    coordinate=coordinate,
                    value=value,
                    raw_source=raw_source,
                    run_id=run_id,
                    session_id=session_id,
                    occurred_at=occurred_at,
                    valid_until=valid_until,
                    dedupe_key=hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest(),
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}",
                )
                continue

            valid_source_event = (
                (
                    source_event in {"SubagentStart", "PreToolUse", "PostToolUse", "PostToolUseFailure"}
                    or (source_event == "SubagentStop" and isinstance(raw_item, Mapping) and raw_item.get("status") == "waiting")
                )
                if operation == "observe"
                else source_event == "SubagentStop"
            )
            if (
                update.get("membership") != "existing_exact_link_only"
                or operation not in {"observe", "remove"}
                or not valid_source_event
                or not isinstance(raw_item, Mapping)
                or not isinstance(raw_item.get("id"), str)
                or not 0 < len(raw_item["id"]) <= 256
                or not isinstance(raw_item.get("status"), str)
                or not 0 < len(raw_item["status"]) <= 32
                or raw_item.get("kind") != "subagent"
                or raw_item.get("id") != update.get("source_agent_id")
            ):
                continue
            agent_id = raw_item["id"]
            clean_item: dict[str, Any] = dict(raw_item)
            clean_item["id"] = agent_id
            clean_item["kind"] = "subagent"
            clean_item["status"] = raw_item["status"]
            if clean_item.get("internal") is None:
                clean_item.pop("internal", None)
            if isinstance(raw_item.get("description"), str):
                clean_item["description"] = raw_item["description"][:512]
            _copy_delegation_item_metadata(clean_item, raw_item)
            tool_call_id = raw_item.get("parent_tool_call_id")
            if tool_call_id is not None:
                if isinstance(tool_call_id, str) and 0 < len(tool_call_id) <= 256:
                    clean_item["parent_tool_call_id"] = tool_call_id
                else:
                    clean_item.pop("parent_tool_call_id", None)
            progress = raw_item.get("native_progress")
            if progress is not None:
                if not isinstance(progress, Mapping):
                    continue
                try:
                    clean_item["native_progress"] = SessionDelegationProgress.model_validate(progress).model_dump(
                        mode="json", exclude_none=True
                    )
                except ValueError:
                    continue
            agent_coordinate = (raw_source, run_id, agent_id)
            subject_key = f"run:{run_id}:agent:{agent_id}"
            if operation == "remove":
                removed_lifecycle_agents[agent_coordinate] = occurred_at
                lifecycle_by_agent[agent_coordinate] = {
                    "operation": "remove",
                    "observed_at": occurred_at.isoformat(),
                }
                facts = [
                    existing
                    for existing in facts
                    if not (
                        existing.family == "delegation_lifecycle"
                        and existing.subject_key == subject_key
                        and existing.source == raw_source
                        and existing.source_epoch == run_id
                        and existing.value.get("operation") == "observe"
                        and existing.value.get("source_event") in {"PreToolUse", "PostToolUse", "PostToolUseFailure", "SubagentStop"}
                    )
                ]
            else:
                if agent_coordinate not in lifecycle_by_agent:
                    state_row = _load_session_state(session_id)
                    decoded_lifecycle: dict[str, Any] = {}
                    if state_row is not None and state_row["delegation_run_id"] == run_id and state_row["delegation_edges_json"]:
                        try:
                            edges_map = json.loads(state_row["delegation_edges_json"])
                        except (TypeError, ValueError, json.JSONDecodeError):
                            edges_map = {}
                        if isinstance(edges_map, dict):
                            candidate_edge = edges_map.get(agent_id)
                            if isinstance(candidate_edge, dict) and str(candidate_edge.get("source") or raw_source) == raw_source:
                                decoded_lifecycle = dict(candidate_edge)
                    lifecycle_by_agent[agent_coordinate] = decoded_lifecycle
                existing_payload = lifecycle_by_agent[agent_coordinate]
                if source_event in {"PreToolUse", "PostToolUse", "PostToolUseFailure", "SubagentStop"}:
                    if agent_coordinate not in removed_lifecycle_agents:
                        removed_at: datetime | None = None
                        if existing_payload.get("operation") == "remove":
                            raw_removed_at = existing_payload.get("observed_at")
                            if isinstance(raw_removed_at, str):
                                try:
                                    removed_at = datetime.fromisoformat(raw_removed_at.replace("Z", "+00:00"))
                                except ValueError:
                                    removed_at = occurred_at
                            else:
                                removed_at = occurred_at
                        removed_lifecycle_agents[agent_coordinate] = removed_at
                    removed_at = removed_lifecycle_agents[agent_coordinate]
                    if removed_at is not None:
                        prior_observed_raw = prior.get("observed_at")
                        prior_observed: datetime | None = None
                        if isinstance(prior_observed_raw, str):
                            try:
                                prior_observed = datetime.fromisoformat(prior_observed_raw.replace("Z", "+00:00"))
                            except ValueError:
                                prior_observed = None
                        if prior_observed is None or prior_observed <= removed_at:
                            continue

                existing_item = (
                    existing_payload.get("item")
                    if existing_payload.get("operation") == "observe" and isinstance(existing_payload.get("item"), Mapping)
                    else {}
                )
                prior_item = next(
                    (
                        it
                        for it in (prior.get("items") or [])
                        if isinstance(it, Mapping) and it.get("kind") == "subagent" and it.get("id") == agent_id
                    ),
                    {},
                )
                fallback_item: dict[str, Any] = {**dict(prior_item), **dict(existing_item)}
                if not isinstance(clean_item.get("description"), str) and isinstance(fallback_item.get("description"), str):
                    clean_item["description"] = fallback_item["description"][:512]
                if "parent_tool_call_id" not in clean_item and isinstance(fallback_item.get("parent_tool_call_id"), str):
                    fallback_tci = fallback_item["parent_tool_call_id"]
                    if 0 < len(fallback_tci) <= 256:
                        clean_item["parent_tool_call_id"] = fallback_tci
                _copy_delegation_item_metadata(clean_item, raw_item, fallback_item)

                prior_progress = prior_item.get("native_progress") if isinstance(prior_item.get("native_progress"), Mapping) else {}
                existing_progress = (
                    existing_item.get("native_progress") if isinstance(existing_item.get("native_progress"), Mapping) else {}
                )
                merged_progress: dict[str, Any] = dict(prior_progress)
                prior_progress_at = _parse_iso_utc(prior_progress.get("observed_at"))
                existing_progress_at = _parse_iso_utc(existing_progress.get("observed_at"))
                if existing_progress:
                    if prior_progress_at is not None and existing_progress_at is not None and prior_progress_at > existing_progress_at:
                        for key in ("current_tool", "last_intent", "tool_count"):
                            if key in existing_progress and key not in prior_progress:
                                merged_progress[key] = existing_progress[key]
                    else:
                        merged_progress.update(existing_progress)
                raw_progress = raw_item.get("native_progress") if isinstance(raw_item.get("native_progress"), Mapping) else None
                if raw_progress is not None and not raw_progress.get("current_tool"):
                    merged_progress.pop("current_tool", None)
                incoming_progress = clean_item.get("native_progress")
                if isinstance(incoming_progress, Mapping):
                    merged_progress.update(incoming_progress)
                if source_event == "PreToolUse" and (raw_progress is None or raw_progress.get("tool_count") is None):
                    prev_count = merged_progress.get("tool_count")
                    merged_progress["tool_count"] = (prev_count if type(prev_count) is int and prev_count >= 0 else 0) + 1
                if merged_progress:
                    try:
                        clean_item["native_progress"] = SessionDelegationProgress.model_validate(merged_progress).model_dump(
                            mode="json", exclude_none=True
                        )
                    except ValueError:
                        pass

                facts = [
                    existing
                    for existing in facts
                    if not (
                        existing.family == "delegation_lifecycle"
                        and existing.subject_key == subject_key
                        and existing.source == raw_source
                        and existing.source_epoch == run_id
                    )
                ]
            value = {
                "authority_class": "provider_runtime",
                "provider": str(event.provider),
                "session_id": session_id,
                "run_id": run_id,
                "source": raw_source,
                "observed_at": occurred_at.isoformat(),
                "operation": operation,
                "item": clean_item,
                "source_event": source_event,
            }
            if len(canonical_value_json(value).encode()) > MAX_VALUE_JSON_BYTES:
                continue
            if operation == "observe":
                lifecycle_by_agent[agent_coordinate] = value
            dedupe_key = hashlib.sha256(f"runtime-delegation-edge:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
            facts.append(
                ReducerFact(
                    family="delegation_lifecycle",
                    subject_key=subject_key,
                    source=raw_source,
                    source_epoch=run_id,
                    source_seq=None,
                    dedupe_key=dedupe_key,
                    evidence_hash=canonical_evidence_hash(value),
                    value=value,
                    observed_at=occurred_at,
                    session_id=session_id,
                    raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
                )
            )
            continue
        previous_items = {
            item["id"]: item for item in prior.get("items", []) or [] if isinstance(item, dict) and isinstance(item.get("id"), str)
        }
        kinds: dict[str, int] = {}
        items: list[dict[str, Any]] | None = None
        raw_items = snapshot.get("items")
        if isinstance(raw_items, list):
            # Reject an oversized or malformed registry rather than manufacture
            # an authoritative empty observation from an invalid producer.
            if len(raw_items) > _DELEGATION_COUNT_LIMIT:
                continue
            items = []
            seen: set[str] = set()
            invalid = False
            for raw in raw_items:
                if not isinstance(raw, Mapping):
                    invalid = True
                    break
                try:
                    item = _normalize_delegation_item(raw, occurred_at=occurred_at, previous_items=previous_items)
                except ValueError:
                    invalid = True
                    break
                if item is None:
                    invalid = True
                    break
                if item["id"] in seen:
                    continue
                seen.add(item["id"])
                items.append(item)
            if invalid:
                continue
            # Out-of-order protection: if a terminal task-notification already landed at or
            # after this delayed snapshot's timestamp, retire those items immediately while
            # never allowing older notifications to evict newer live observations.
            retired_from_notifs: list[dict[str, Any]] = []
            if items:
                by_task_id, by_tool_use_id = _recent_terminal_task_notifications(
                    connection,
                    session_id=session_id,
                    since=occurred_at - _DELEGATION_TERMINAL_CLOCK_SKEW,
                )
                if by_task_id or by_tool_use_id:
                    remaining_items: list[dict[str, Any]] = []
                    for it in items:
                        hit = _lookup_terminal_task_notification(
                            it,
                            by_task_id=by_task_id,
                            by_tool_use_id=by_tool_use_id,
                        )
                        if hit is None:
                            remaining_items.append(it)
                            continue
                        notif_at, norm_status, summary = hit
                        retired_from_notifs.append(
                            _terminal_delegation_record(
                                it,
                                status=norm_status,
                                ended_at=notif_at,
                                fallback_description=summary,
                            )
                        )
                    items = remaining_items
            count, kinds = _delegation_active_summary(items)
        else:
            retired_from_notifs = []
            raw_kinds = snapshot.get("kinds")
            if isinstance(raw_kinds, Mapping):
                for kind, amount in list(raw_kinds.items())[:_DELEGATION_KIND_LIMIT]:
                    if isinstance(kind, str) and kind and type(amount) is int and 0 < amount <= _DELEGATION_COUNT_LIMIT:
                        kinds[kind] = amount
            raw_count = snapshot.get("count")
            count = raw_count if type(raw_count) is int and 0 <= raw_count <= _DELEGATION_COUNT_LIMIT else sum(kinds.values())
        recent_items = None
        raw_recent = snapshot.get("recent_items")
        if isinstance(raw_recent, list) and len(raw_recent) <= _DELEGATION_COUNT_LIMIT:
            recent_items = []
            for raw in raw_recent:
                if not isinstance(raw, Mapping) or raw.get("status") not in {"completed", "failed", "cancelled", "aborted"}:
                    continue
                if any(
                    not isinstance(raw.get(key), str) or not raw[key].strip() or len(raw[key]) > bound
                    for key, bound in (("id", 256), ("kind", 32))
                ):
                    continue
                fields = {
                    key: raw[key]
                    for key in (
                        "id",
                        "kind",
                        "status",
                        "description",
                        "agent_type",
                        "model",
                        "is_fork",
                        "parent_agent_id",
                        "spawn_depth",
                        "registered_at",
                        "ended_at",
                        "native_progress",
                    )
                    if key in raw
                }
                try:
                    terminal = SessionDelegationTaskResponse.model_validate(fields).model_dump(mode="json", exclude_none=True)
                except ValueError:
                    continue
                terminal["first_observed_at"] = occurred_at.isoformat()
                _copy_delegation_item_metadata(terminal, raw)
                for key, bound in (("parent_tool_call_id", 256), ("native_child_id", 256), ("native_child_source_path", 2048)):
                    if isinstance(raw.get(key), str) and 0 < len(raw[key]) <= bound:
                        terminal[key] = raw[key]
                recent_items.append(terminal)
            if raw_recent and not recent_items:
                recent_items = None
        # Reversible retirement: keep prior terminal items that are still absent
        # from the new active registry, dropping any id that re-opened.
        active_snapshot_ids = {it["id"] for it in (items or []) if isinstance(it.get("id"), str)}
        prior_recent_snapshot = [
            dict(it) for it in (prior.get("recent_items") or []) if isinstance(it, Mapping) and it.get("id") not in active_snapshot_ids
        ]
        if recent_items is not None:
            filtered_snapshot_recent = [it for it in recent_items if it.get("id") not in active_snapshot_ids]
            recent_items = _merge_recent_delegation_items(prior_recent_snapshot, filtered_snapshot_recent + retired_from_notifs)
        elif prior_recent_snapshot or retired_from_notifs:
            recent_items = _merge_recent_delegation_items(prior_recent_snapshot, retired_from_notifs)
        raw_freshness = snapshot.get("freshness_ms")
        freshness_ms = (
            raw_freshness
            if type(raw_freshness) is int and 0 < raw_freshness <= _DELEGATION_DEFAULT_FRESHNESS_MS
            else _DELEGATION_DEFAULT_FRESHNESS_MS
        )
        valid_until = occurred_at + timedelta(milliseconds=freshness_ms)
        value = {
            "authority_class": "provider_runtime",
            "provider": str(event.provider),
            "session_id": session_id,
            "run_id": run_id,
            "count": count,
            "kinds": kinds,
            "items": items,
            "recent_items": recent_items,
            "source": raw_source,
            "observed_at": occurred_at.isoformat(),
            "valid_until": valid_until.isoformat(),
        }
        # The producer's statement that its own loop is blocked on this work
        # (an open Antigravity prompt waits for every worker to report back),
        # not merely running beside it.
        if snapshot.get("blocks_parent") is True and count > 0:
            value["blocks_parent"] = True
        # An invalid registry must not poison the enclosing parent activity
        # batch or renew the previous observation. Never truncate it to fit.
        if len(canonical_value_json(value).encode()) > MAX_DELEGATION_VALUE_JSON_BYTES:
            continue
        if not prior.get("observed_at") or occurred_at >= datetime.fromisoformat(prior["observed_at"].replace("Z", "+00:00")):
            prior_by_run[coordinate] = value
        dedupe_key = hashlib.sha256(f"runtime-delegation:{raw_source}:{event.dedupe_key}:{run_id}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="delegation",
                subject_key=f"run:{run_id}",
                source=raw_source,
                source_epoch=run_id,
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=occurred_at,
                session_id=session_id,
                valid_until=valid_until,
                raw_locator=f"runtime:{raw_source}:{event.dedupe_key}"[:1024],
            )
        )
    return facts


def _sanitize_runtime_usage(raw: Mapping[str, Any]) -> dict[str, Any] | None:
    out: dict[str, Any] = {}
    raw_ctx = raw.get("context")
    if isinstance(raw_ctx, Mapping):
        ctx: dict[str, Any] = {}
        if type(raw_ctx.get("tokens")) is int and raw_ctx["tokens"] >= 0:
            ctx["tokens"] = raw_ctx["tokens"]
        if type(raw_ctx.get("window")) is int and raw_ctx["window"] > 0:
            ctx["window"] = raw_ctx["window"]
        if type(raw_ctx.get("compaction_threshold")) is int and raw_ctx["compaction_threshold"] > 0:
            ctx["compaction_threshold"] = raw_ctx["compaction_threshold"]
        if type(raw_ctx.get("auto_compact_window")) is int and raw_ctx["auto_compact_window"] > 0:
            ctx["auto_compact_window"] = raw_ctx["auto_compact_window"]
        pct = _canonical_decimal_str(raw_ctx.get("percent"))
        if pct is not None:
            ctx["percent"] = pct
        if ctx:
            out["context"] = ctx
    cost = _canonical_decimal_str(raw.get("cost_usd"))
    if cost is not None:
        out["cost_usd"] = cost
    if type(raw.get("started_at")) is int and raw["started_at"] >= 0:
        out["started_at"] = raw["started_at"]
    if type(raw.get("cumulative_duration_ms")) is int and raw["cumulative_duration_ms"] >= 0:
        out["cumulative_duration_ms"] = raw["cumulative_duration_ms"]
    raw_limits = raw.get("rate_limits")
    if isinstance(raw_limits, list):
        limits: list[dict[str, Any]] = []
        for item in raw_limits[:8]:
            if not isinstance(item, Mapping):
                continue
            kind = str(item.get("kind") or "").strip()[:64]
            if not kind:
                continue
            entry: dict[str, Any] = {"kind": kind}
            pct_used = _canonical_decimal_str(item.get("percent_used"))
            if pct_used is not None:
                entry["percent_used"] = pct_used
            resets = item.get("resets_at")
            if isinstance(resets, str) and resets.strip():
                entry["resets_at"] = resets.strip()[:64]
            limits.append(entry)
        if limits:
            out["rate_limits"] = limits
    return out or None


def _sanitize_runtime_crons(raw_crons: list[Any]) -> list[dict[str, Any]]:
    bounded: list[dict[str, Any]] = []
    for cron in raw_crons[:32]:
        if not isinstance(cron, Mapping):
            continue
        cron_id = str(cron.get("id") or "").strip()[:256]
        schedule = str(cron.get("schedule") or "").strip()[:64]
        if not cron_id or not schedule:
            continue
        item: dict[str, Any] = {
            "id": cron_id,
            "schedule": schedule,
            "recurring": bool(cron.get("recurring")),
        }
        prompt = cron.get("prompt")
        if isinstance(prompt, str) and prompt.strip():
            item["prompt"] = prompt.strip()[:256]
        bounded.append(item)
    return bounded


def _runtime_meta_facts(connection, *, events: list[Any]) -> list[ReducerFact]:
    """Store live session usage, crons, and permission mode without mutating branch readiness."""
    state_table = LiveSessionState.__table__
    candidate_events: list[Any] = []
    session_ids: set[str] = set()
    for event in sorted(events, key=lambda item: _as_aware_utc(item.occurred_at) or datetime.min.replace(tzinfo=UTC)):
        if event.session_id is None:
            continue
        payload = event.payload or {}
        if not isinstance(payload, Mapping):
            continue
        has_usage = isinstance(payload.get("session_usage"), Mapping)
        has_crons = isinstance(payload.get("session_crons"), list)
        has_mode = isinstance(payload.get("permission_mode"), str) and bool(payload["permission_mode"].strip())
        has_failure = isinstance(payload.get("provider_failure"), Mapping)
        if has_usage or has_crons or has_mode or has_failure:
            candidate_events.append(event)
            session_ids.add(str(event.session_id))
    if not candidate_events:
        return []

    state_by_session: dict[str, dict[str, Any]] = {}
    for row in connection.execute(
        select(state_table.c.session_id, state_table.c.runtime_meta_json).where(
            state_table.c.session_id.in_(sorted(session_ids)),
            state_table.c.runtime_meta_json.is_not(None),
        )
    ).mappings():
        try:
            decoded = json.loads(row["runtime_meta_json"])
        except (TypeError, ValueError, json.JSONDecodeError):
            continue
        if isinstance(decoded, dict):
            state_by_session[str(row["session_id"])] = decoded

    dirty: dict[str, tuple[datetime, str]] = {}
    for event in candidate_events:
        occurred_at = _as_aware_utc(event.occurred_at)
        if occurred_at is None:
            continue
        session_id = str(event.session_id)
        payload = event.payload or {}
        state = dict(state_by_session.get(session_id) or {})
        changed = False

        raw_usage = payload.get("session_usage")
        if isinstance(raw_usage, Mapping):
            clean_usage = _sanitize_runtime_usage(raw_usage)
            existing_usage_at = _parse_iso_utc(state.get("session_usage_at"))
            if clean_usage is not None and (existing_usage_at is None or occurred_at >= existing_usage_at):
                state["session_usage"] = clean_usage
                state["session_usage_at"] = occurred_at.isoformat()
                changed = True

        raw_crons = payload.get("session_crons")
        if isinstance(raw_crons, list):
            clean_crons = _sanitize_runtime_crons(raw_crons)
            existing_crons_at = _parse_iso_utc(state.get("session_crons_at"))
            if existing_crons_at is None or occurred_at >= existing_crons_at:
                state["session_crons"] = clean_crons
                state["session_crons_at"] = occurred_at.isoformat()
                changed = True

        raw_mode = payload.get("permission_mode")
        if isinstance(raw_mode, str) and raw_mode.strip():
            clean_mode = raw_mode.strip()[:64]
            existing_mode_at = _parse_iso_utc(state.get("permission_mode_at"))
            if existing_mode_at is None or occurred_at >= existing_mode_at:
                state["permission_mode"] = clean_mode
                state["permission_mode_at"] = occurred_at.isoformat()
                changed = True

        raw_failure = payload.get("provider_failure")
        if isinstance(raw_failure, Mapping):
            failure = _sanitize_runtime_failure(raw_failure, occurred_at=occurred_at)
            known = [dict(item) for item in state.get("provider_failures") or [] if isinstance(item, Mapping)]
            if failure is not None and all(item.get("at") != failure["at"] for item in known):
                known.append(failure)
                known.sort(key=lambda item: str(item.get("at")))
                state["provider_failures"] = known[-_RUNTIME_FAILURES_KEPT:]
                changed = True

        if not changed:
            continue
        existing_obs = _parse_iso_utc(state.get("observed_at"))
        latest_obs = occurred_at if existing_obs is None or occurred_at >= existing_obs else existing_obs
        state["session_id"] = session_id
        state["observed_at"] = latest_obs.isoformat()
        state_by_session[session_id] = state
        dirty[session_id] = (latest_obs, str(event.dedupe_key or "-"))

    facts: list[ReducerFact] = []
    for session_id, (observed_at, dedupe_suffix) in dirty.items():
        value = state_by_session[session_id]
        if len(canonical_value_json(value).encode()) > MAX_VALUE_JSON_BYTES:
            continue
        dedupe_key = hashlib.sha256(f"runtime-meta:{session_id}:{dedupe_suffix}:{observed_at.isoformat()}".encode()).hexdigest()
        facts.append(
            ReducerFact(
                family="runtime_meta",
                subject_key=f"session:{session_id}",
                source="runtime_meta",
                source_epoch="",
                source_seq=None,
                dedupe_key=dedupe_key,
                evidence_hash=canonical_evidence_hash(value),
                value=value,
                observed_at=observed_at,
                session_id=session_id,
                valid_until=None,
                raw_locator=f"runtime_meta:{session_id}:{dedupe_suffix}"[:1024],
            )
        )
    return facts
