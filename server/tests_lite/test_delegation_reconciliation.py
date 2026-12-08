"""Regression tests for Phase 1 delegation reconciliation, ownership filtering,
child titles, turn_end pending_background_agents, and compaction_threshold."""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta
from types import SimpleNamespace
from uuid import uuid4

from tests_lite.live_catalog_harness import live_catalog as live_catalog
from tests_lite.live_catalog_harness import live_catalog_client as live_catalog_client
from zerg.catalogd.store import _delegation_active_summary
from zerg.catalogd.store import _extract_terminal_task_notifications
from zerg.catalogd.store import _is_interim_task_notification
from zerg.catalogd.store import _lookup_terminal_task_notification
from zerg.routers.agents_storage_v2 import _select_provider_title
from zerg.services.session_provider_facts import last_turn
from zerg.services.session_provider_facts import project_session_hud
from zerg.services.session_provider_facts import turn_ends_by_event
from zerg.services.storage_v2_workspace import _page_items


def test_interim_waiting_task_notifications_are_not_terminal():
    now = datetime(2026, 12, 6, 21, 37, 0, tzinfo=UTC)
    facts = [
        # Structural interim flag from new parser.
        {
            "kind": "delegation.task_notification",
            "at": now.isoformat(),
            "payload": {
                "task_id": "a3e27cb37ec3ea27a",
                "status": "completed",
                "summary": 'Agent "W2: first import experience" is waiting on its own background work',
                "interim": True,
            },
        },
        # Legacy pre-fix Claude fact without structural interim flag.
        {
            "kind": "delegation.task_notification",
            "at": now.isoformat(),
            "payload": {
                "task_id": "acf86189bcfa6500a",
                "status": "completed",
                "summary": 'Agent "W2: account deletion" is waiting on its own background work',
                "note": "This agent stopped with background work of its own still running. The result below may be interim.",
            },
        },
        # Genuinely finished agent (carries resumable note, NOT interim).
        {
            "kind": "delegation.task_notification",
            "at": now.isoformat(),
            "payload": {
                "task_id": "a071b3348cc0dc290",
                "status": "completed",
                "summary": 'Agent "Decouple normalizer from shipper" finished',
                "note": "A task-notification fires each time this agent stops with no live background children of its own.",
            },
        },
    ]

    assert _is_interim_task_notification(facts[0]["payload"]) is True
    assert _is_interim_task_notification(facts[1]["payload"]) is True
    assert _is_interim_task_notification(facts[2]["payload"]) is False

    terminal = _extract_terminal_task_notifications(facts, default_at=now)
    assert [entry[0] for entry in terminal] == ["a071b3348cc0dc290"]


def test_stale_terminal_notification_cannot_evict_newer_live_observation():
    live_at = datetime(2026, 12, 6, 22, 40, 32, tzinfo=UTC)
    old_notif_at = datetime(2026, 12, 6, 22, 36, 14, tzinfo=UTC)
    fresh_notif_at = datetime(2026, 12, 6, 22, 40, 40, tzinfo=UTC)

    live_item = {
        "id": "a2ace0713c6986aaf",
        "kind": "subagent",
        "status": "running",
        "first_observed_at": (live_at - timedelta(minutes=20)).isoformat(),
        "last_live_observed_at": live_at.isoformat(),
    }

    # Notification older than last_live_observed_at - 5s is ignored.
    stale_hit = _lookup_terminal_task_notification(
        live_item,
        by_task_id={"a2ace0713c6986aaf": (old_notif_at, "completed", "Earlier turn finished")},
        by_tool_use_id={},
    )
    assert stale_hit is None

    # Newer notification retires the item cleanly.
    fresh_hit = _lookup_terminal_task_notification(
        live_item,
        by_task_id={"a2ace0713c6986aaf": (fresh_notif_at, "completed", "Done")},
        by_tool_use_id={},
    )
    assert fresh_hit is not None
    assert fresh_hit[1] == "completed"


def test_internal_items_excluded_from_active_summary():
    count, kinds = _delegation_active_summary(
        [
            {"id": "agent-1", "kind": "subagent", "status": "running"},
            {"id": "sskr2vo12", "kind": "monitor", "status": "running", "internal": True},
        ]
    )
    assert count == 1
    assert kinds == {"subagent": 1}


def test_select_provider_title_uses_delegation_metadata_description():
    facts = [
        {
            "kind": "delegation.metadata",
            "source_position": 0,
            "payload": {
                "metadata": {
                    "agent_type": "general-purpose",
                    "description": "W2: first import experience",
                }
            },
        }
    ]
    assert _select_provider_title(facts) == ("W2: first import experience", "provider")


def test_projection_filters_subagent_queue_operation_shells_but_keeps_parent_notices():
    sid = uuid4()
    session = SimpleNamespace(
        provider="claude",
        runtime_display=SimpleNamespace(lifecycle="open"),
        session_state=SimpleNamespace(
            run=None,
            delegation=SimpleNamespace(
                items=[SimpleNamespace(id="a3e27cb37ec3ea27a", kind="subagent")],
                recent_items=[],
            ),
        ),
    )
    base_ts = "2026-12-06T21:37:00Z"
    events = [
        {
            "event_id": "ev-parent-call",
            "cursor": "c1",
            "role": "assistant",
            "tool_name": "Bash",
            "tool_call_id": "toolu_parent_bg",
            "tool_input_json": {"command": "echo hi", "run_in_background": True},
            "timestamp": base_ts,
            "raw_locator": {"source_position": 100, "event_subordinal": 0},
        },
        # Parent-owned queue-operation shell: MUST be kept.
        {
            "event_id": "ev-parent-notice",
            "cursor": "c2",
            "role": "system",
            "interaction_kind": "provider_notification",
            "content_text": 'Background command "echo hi" completed (exit code 0)',
            "timestamp": "2026-12-06T21:37:10Z",
            "raw_locator": {"source_position": 200, "event_subordinal": 0},
        },
        # Subagent-owned queue-operation shell (tool_use_id absent from parent): MUST be dropped.
        {
            "event_id": "ev-subagent-shell",
            "cursor": "c3",
            "role": "system",
            "interaction_kind": "provider_notification",
            "content_text": 'Background command "until gh run view ..." completed (exit code 0)',
            "timestamp": "2026-12-06T21:37:20Z",
            "raw_locator": {"source_position": 300, "event_subordinal": 0},
        },
        # Parent agent completion with NO tool_use_id: MUST be kept.
        {
            "event_id": "ev-agent-done",
            "cursor": "c4",
            "role": "system",
            "interaction_kind": "provider_notification",
            "content_text": 'Agent "W2: first import experience" finished',
            "timestamp": "2026-12-06T21:37:30Z",
            "raw_locator": {"source_position": 400, "event_subordinal": 0},
        },
    ]
    facts = [
        {
            "kind": "delegation.task_notification",
            "at": "2026-12-06T21:37:10Z",
            "source_position": 200,
            "payload": {
                "task_id": "b_parent",
                "tool_use_id": "toolu_parent_bg",
                "source": "queue_operation",
                "stream_kind": "shell",
                "status": "completed",
                "summary": 'Background command "echo hi" completed (exit code 0)',
            },
        },
        {
            "kind": "delegation.task_notification",
            "at": "2026-12-06T21:37:20Z",
            "source_position": 300,
            "payload": {
                "task_id": "b_child",
                "tool_use_id": "toolu_subagent_only",
                "source": "queue_operation",
                "stream_kind": "shell",
                "status": "completed",
                "summary": 'Background command "until gh run view ..." completed (exit code 0)',
            },
        },
        {
            "kind": "delegation.task_notification",
            "at": "2026-12-06T21:37:30Z",
            "source_position": 400,
            "payload": {
                "task_id": "a3e27cb37ec3ea27a",
                "source": "queue_operation",
                "stream_kind": "agent",
                "status": "completed",
                "summary": 'Agent "W2: first import experience" finished',
            },
        },
    ]

    projected, _ = _page_items(
        owner_id=1,
        session_id=sid,
        session=session,
        anchor="tail",
        cursor=None,
        page={"events": events, "total": len(events), "has_more": False},
        receipts=[],
        facts=facts,
        media_refs=[],
    )
    projected_ids = [item["event"]["id"] for item in projected]
    assert "ev-parent-notice" in projected_ids
    assert "ev-agent-done" in projected_ids
    assert "ev-subagent-shell" not in projected_ids


def test_turn_end_carries_pending_background_agents_and_usage_keeps_denominators_separate():
    facts = [
        {
            "kind": "turn.duration",
            "at": datetime(2026, 12, 6, 21, 37, 31, tzinfo=UTC),
            "source_position": 4021,
            "payload": {"duration_ms": 2746, "message_count": 861, "pending_background_agents": 3},
        },
        {
            "kind": "step.usage",
            "at": datetime(2026, 12, 6, 21, 37, 30, tzinfo=UTC),
            "source_position": 4019,
            "payload": {
                "model": "claude-opus-5-5",
                "context_tokens": 380000,
                "output_tokens": 223,
            },
        },
    ]
    events = [
        {"event_id": "reply-1", "role": "assistant", "timestamp": "2026-12-06T21:37:31Z"},
    ]
    decorations = turn_ends_by_event(facts, events, page_is_tail=True)
    assert decorations["reply-1"]["pending_background_agents"] == 3
    lt = last_turn(facts, decorations)
    assert lt is not None and lt["pending_background_agents"] == 3

    projected = project_session_hud(
        facts,
        runtime_meta={
            "session_usage": {"context": {"tokens": 380000, "window": 1000000, "percent": 76, "auto_compact_window": 500000}},
            "session_usage_at": "2026-12-06T21:37:32Z",
        },
        base_hud={"provider": "claude"},
    )
    usage = projected["usage_latest"]
    assert usage["context_window"] == 1000000
    assert usage["compaction_threshold"] == 500000
    # used_percent stays strictly anchored to context_window (38.0%), never mixed with 500k compact cap.
    assert usage["used_percent"] == 38.0


def test_select_provider_title_falls_back_to_codex_agent_nickname():
    facts = [
        {
            "kind": "delegation.metadata",
            "source_position": 0,
            "payload": {
                "metadata": {
                    "agent_nickname": "Ptolemy",
                    "agent_role": "explorer",
                    "depth": 1,
                }
            },
        }
    ]
    assert _select_provider_title(facts) == ("Ptolemy", "provider")


def test_cross_provider_active_child_sessions_project_into_delegation_when_no_registry_speaks():
    from zerg.services.session_state_contract import SessionDelegationFacts
    from zerg.services.session_state_facts_projector import _with_active_child_sessions

    now = datetime(2026, 12, 6, 22, 0, 0, tzinfo=UTC)
    catalog_facts = {
        "active_child_sessions": [
            {
                "session_id": "child-codex-1",
                "description": "Ptolemy",
                "agent_type": "explorer",
                "model": "gpt-5.4",
                "spawn_depth": 1,
                "live_status": "running",
                "live_observed_at": (now - timedelta(seconds=5)).isoformat(),
                "live_valid_until": (now + timedelta(seconds=55)).isoformat(),
                "live_current_tool": "Bash",
                "live_step_label": "Running tests",
                "tokens": 42_100,
                "duration_ms": 18_500,
                "started_at": (now - timedelta(seconds=20)).isoformat(),
                "last_activity_at": (now - timedelta(seconds=5)).isoformat(),
            },
            {
                "session_id": "child-codex-2",
                "description": "Ada",
                "agent_type": "worker",
                "parent_agent_id": "child-codex-1",
                "spawn_depth": 2,
                "live_status": "waiting",
                "live_observed_at": (now - timedelta(seconds=10)).isoformat(),
                "live_valid_until": (now + timedelta(seconds=50)).isoformat(),
                "started_at": (now - timedelta(seconds=15)).isoformat(),
                "last_activity_at": (now - timedelta(seconds=10)).isoformat(),
            },
            # Expired child must NOT be projected.
            {
                "session_id": "child-codex-stale",
                "description": "Stale",
                "live_status": "running",
                "live_valid_until": (now - timedelta(seconds=1)).isoformat(),
            },
        ]
    }

    projected = _with_active_child_sessions(SessionDelegationFacts(), catalog_facts=catalog_facts, now=now)
    assert projected.state == "pending"
    assert projected.source == "child_sessions"
    assert projected.count == 2
    assert projected.kinds == {"subagent": 2}
    assert projected.items is not None
    assert [item.id for item in projected.items] == ["child-codex-1", "child-codex-2"]
    assert projected.items[0].description == "Ptolemy"
    assert projected.items[0].agent_type == "explorer"
    assert projected.items[0].session_id == "child-codex-1"
    assert projected.items[0].native_progress is not None
    assert projected.items[0].native_progress.current_tool == "Bash"
    assert projected.items[0].native_progress.tokens == 42_100
    assert projected.items[1].parent_agent_id == "child-codex-1"
    assert projected.items[1].spawn_depth == 2

    # An authoritative empty provider registry (items=[]) ALWAYS wins over active_child_sessions.
    empty_registry = SessionDelegationFacts(state="none", count=0, kinds={}, items=[], source="claude_hook")
    kept = _with_active_child_sessions(empty_registry, catalog_facts=catalog_facts, now=now)
    assert kept.state == "none"
    assert kept.items == []
    assert kept.source == "claude_hook"


def test_terminal_delegation_statuses_parity_and_timed_out():
    from zerg.catalogd.store import TERMINAL_DELEGATION_STATUSES as store_terminal
    from zerg.services.session_state_contract import TERMINAL_DELEGATION_STATUSES as contract_terminal

    assert store_terminal == contract_terminal
    assert "timed_out" in store_terminal
    now = datetime(2026, 12, 6, 21, 37, 0, tzinfo=UTC)
    entries = _extract_terminal_task_notifications(
        [{"kind": "delegation.task_notification", "at": now.isoformat(), "payload": {"task_id": "t-1", "status": "timed_out"}}],
        default_at=now,
    )
    assert [e[0] for e in entries] == ["t-1"]
    assert entries[0][2] == "failed"


def test_sync_agents_reversible_retirement_and_stale_monitor_expiry(live_catalog, live_catalog_client):
    from tests_lite.test_delegation_lifecycle import DEVICE_ID
    from tests_lite.test_delegation_lifecycle import PROVIDER
    from tests_lite.test_delegation_lifecycle import _event
    from tests_lite.test_delegation_lifecycle import _post_event
    from tests_lite.test_delegation_lifecycle import _seed_running_session
    from tests_lite.test_delegation_lifecycle import _task
    from tests_lite.test_delegation_lifecycle import _workspace_state
    from zerg.services.session_runtime import runtime_key_for_session

    email = "reversible-and-expiry@example.test"
    owner = live_catalog.create_user(email)
    token = live_catalog.create_device_token(owner_id=owner, device_id=DEVICE_ID)
    session_id, thread_id, run_id = _seed_running_session(live_catalog, owner_id=owner)
    now = datetime.now(UTC).replace(microsecond=0)
    stale_time = now - timedelta(minutes=35)
    fresh_time = now - timedelta(minutes=10)

    # 1. Seed a full snapshot on the SAME source ("claude_mod_state") 35m ago with agent-1 + mon-stale.
    seed_stale = _event(
        session_id=session_id,
        thread_id=thread_id,
        run_id=run_id,
        occurred_at=stale_time,
        dedupe_key="seed-stale-snapshot",
        items=[
            _task("agent-1", "subagent", "running", "W2: first import"),
            _task("mon-stale", "monitor", "running", "old gh watch"),
        ],
        snapshot_observed_at=stale_time,
    )
    seed_stale["source"] = "claude_mod_state"
    _post_event(live_catalog_client, token=token, event=seed_stale)

    # 1b. Seed a fresher monitor 10m ago (still within 30m default freshness) via TaskCreated upsert.
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_mod_state",
            "kind": "phase_signal",
            "phase": "idle",
            "tool_name": None,
            "occurred_at": fresh_time.isoformat(),
            "freshness_ms": 120_000,
            "dedupe_key": "seed-fresh-mon",
            "payload": {
                "delegation_update": {
                    "operation": "observe",
                    "source_event": "TaskCreated",
                    "membership": "upsert",
                    "item": _task("mon-fresh", "monitor", "running", "active gh watch"),
                }
            },
        },
    )

    # 2. A fresh sync_agents reports only agent-1; mon-stale (35m old) expires while mon-fresh (10m old) stays!
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_mod_state",
            "kind": "phase_signal",
            "phase": "idle",
            "tool_name": None,
            "occurred_at": (now - timedelta(seconds=10)).isoformat(),
            "freshness_ms": 120_000,
            "dedupe_key": "sync-drop-stale-mon",
            "payload": {
                "delegation_update": {
                    "operation": "sync_agents",
                    "source_event": "ClaudeModState",
                    "observed_at": (now - timedelta(seconds=10)).isoformat(),
                    "items": [_task("agent-1", "subagent", "running", "W2: first import")],
                }
            },
        },
    )
    state = _workspace_state(live_catalog_client, live=live_catalog, owner_id=owner, email=email, session_id=session_id)
    assert {it["id"] for it in state["delegation"]["items"]} == {"agent-1", "mon-fresh"}

    # 3. agent-1 briefly disappears (retired to recent_items), then resumes in next sync_agents -> leaves recent_items!
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_mod_state",
            "kind": "phase_signal",
            "phase": "idle",
            "tool_name": None,
            "occurred_at": (now - timedelta(seconds=5)).isoformat(),
            "freshness_ms": 120_000,
            "dedupe_key": "sync-pause-agent",
            "payload": {
                "delegation_update": {
                    "operation": "sync_agents",
                    "source_event": "ClaudeModState",
                    "observed_at": (now - timedelta(seconds=5)).isoformat(),
                    "items": [],
                }
            },
        },
    )
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_mod_state",
            "kind": "phase_signal",
            "phase": "idle",
            "tool_name": None,
            "occurred_at": now.isoformat(),
            "freshness_ms": 120_000,
            "dedupe_key": "sync-resume-agent",
            "payload": {
                "delegation_update": {
                    "operation": "sync_agents",
                    "source_event": "ClaudeModState",
                    "observed_at": now.isoformat(),
                    "items": [_task("agent-1", "subagent", "running", "W2: first import")],
                }
            },
        },
    )
    resumed = _workspace_state(live_catalog_client, live=live_catalog, owner_id=owner, email=email, session_id=session_id)
    assert {it["id"] for it in resumed["delegation"]["items"]} == {"agent-1", "mon-fresh"}
    assert all(it["id"] != "agent-1" for it in (resumed["delegation"].get("recent_items") or []))


def test_claude_console_untyped_delegation_enriched_by_claude_hook_lifecycle(live_catalog, live_catalog_client):
    """When claude_console writes a fresher bare snapshot than claude_hook, hook lifecycle + snapshot metadata must survive."""
    from tests_lite.test_delegation_lifecycle import DEVICE_ID
    from tests_lite.test_delegation_lifecycle import PROVIDER
    from tests_lite.test_delegation_lifecycle import _post_event
    from tests_lite.test_delegation_lifecycle import _seed_running_session
    from tests_lite.test_delegation_lifecycle import _workspace_state
    from zerg.services.session_runtime import runtime_key_for_session

    now = datetime.now(UTC).replace(microsecond=0)
    email = "console-hook-merge@example.test"
    owner = live_catalog.create_user(email)
    token = live_catalog.create_device_token(owner_id=owner, device_id=DEVICE_ID)
    session_id, thread_id, run_id = _seed_running_session(live_catalog, owner_id=owner)

    # 1. claude_hook writes a typed delegation snapshot + live PostToolUse lifecycle update.
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_hook",
            "kind": "phase_signal",
            "phase": "idle",
            "tool_name": None,
            "occurred_at": (now - timedelta(seconds=20)).isoformat(),
            "freshness_ms": 120_000,
            "dedupe_key": "hook-stop-snapshot",
            "payload": {
                "delegation": {
                    "observed_at": (now - timedelta(seconds=20)).isoformat(),
                    "count": 1,
                    "kinds": {"subagent": 1},
                    "items": [
                        {
                            "id": "a0f81ee611cd93c2f",
                            "kind": "subagent",
                            "status": "running",
                            "description": "Security review of Longhouse",
                            "agent_type": "general-purpose",
                            "model": "claude-opus-5-5",
                            "parent_tool_call_id": "toolu_sec_1",
                            "spawn_depth": 1,
                        }
                    ],
                }
            },
        },
    )
    # Console turn finishes and parks while the background subagent keeps running.
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_print",
            "kind": "terminal_signal",
            "occurred_at": (now - timedelta(seconds=19)).isoformat(),
            "dedupe_key": "console-turn-parked",
            "payload": {"terminal_state": "run_completed", "invocation_state": "parked", "pending_count": 1},
        },
    )
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_hook",
            "kind": "delegation_signal",
            "occurred_at": (now - timedelta(seconds=5)).isoformat(),
            "dedupe_key": "hook-subagent-post-tool",
            "payload": {
                "delegation_update": {
                    "membership": "existing_exact_link_only",
                    "operation": "observe",
                    "source_event": "PostToolUse",
                    "source_agent_id": "a0f81ee611cd93c2f",
                    "observed_at": (now - timedelta(seconds=5)).isoformat(),
                    "item": {
                        "id": "a0f81ee611cd93c2f",
                        "kind": "subagent",
                        "status": "running",
                        "description": "Security review of Longhouse",
                        "agent_type": "general-purpose",
                        "model": "claude-opus-5-5",
                        "parent_tool_call_id": "toolu_sec_1",
                        "spawn_depth": 1,
                        "native_progress": {
                            "observed_at": (now - timedelta(seconds=5)).isoformat(),
                            "status": "thinking",
                            "last_intent": "Check run_id path joins",
                            "tool_count": 42,
                        },
                    },
                }
            },
        },
    )

    # 2. Older claude_console engine writes a fresher bare `kind: "other"` snapshot.
    _post_event(
        live_catalog_client,
        token=token,
        event={
            "runtime_key": runtime_key_for_session(PROVIDER, str(session_id)),
            "session_id": str(session_id),
            "thread_id": str(thread_id),
            "run_id": run_id,
            "provider": PROVIDER,
            "device_id": DEVICE_ID,
            "source": "claude_console",
            "kind": "delegation_signal",
            "occurred_at": now.isoformat(),
            "dedupe_key": "console-bare-snapshot",
            "payload": {
                "delegation": {
                    "observed_at": now.isoformat(),
                    "count": 1,
                    "kinds": {"other": 1},
                    "items": [
                        {
                            "id": "a0f81ee611cd93c2f",
                            "kind": "other",
                            "status": "running",
                            "description": "Security review of Longhouse",
                        }
                    ],
                }
            },
        },
    )

    state = _workspace_state(live_catalog_client, live=live_catalog, owner_id=owner, email=email, session_id=session_id)
    assert state["delegation"]["state"] == "pending"
    assert state["delegation"]["kinds"] == {"subagent": 1}
    assert len(state["delegation"]["items"]) == 1
    item = state["delegation"]["items"][0]
    assert item["kind"] == "subagent"
    assert item["agent_type"] == "general-purpose"
    assert item["model"] == "claude-opus-5-5"
    assert item["spawn_depth"] == 1
    assert item["native_progress"]["step_label"] == "Check run_id path joins"
    assert item["native_progress"]["tool_count"] == 42
    # Must read as active/working, NOT idle/quiet "1 task still running"!
    assert state["presentation"]["primary"]["key"] == "delegated_work"
    assert state["presentation"]["primary"]["tone"] == "active"
    assert "agent" in state["presentation"]["primary"]["label"]
    assert "task" not in state["presentation"]["primary"]["label"]
    assert state["presentation"]["signal"]["state"] == "working"


def test_claude_print_live_preview_ignores_subagent_parent_tool_use_id():
    """Subagent assistant tool_use and thinking deltas must never hijack the parent session's live preview."""
    from types import SimpleNamespace

    from zerg.services.session_live_previews import live_preview_candidate_from_runtime_event
    from zerg.services.session_live_previews import reasoning_step

    sid = uuid4()
    sub_tool_ev = SimpleNamespace(
        kind="progress_signal",
        provider="claude",
        source="claude_print",
        session_id=sid,
        thread_id=uuid4(),
        occurred_at=datetime.now(UTC),
        payload={
            "progress_kind": "claude_print_stream",
            "seq": 10,
            "event": {
                "type": "assistant",
                "parent_tool_use_id": "toolu_parent_agent",
                "message": {"content": [{"type": "tool_use", "id": "toolu_child_bash", "name": "Bash", "input": {"command": "ls"}}]},
            },
        },
    )
    assert live_preview_candidate_from_runtime_event(sub_tool_ev, observation_id="obs-1") is None

    sub_think_ev = SimpleNamespace(
        kind="progress_signal",
        provider="claude",
        source="claude_print",
        session_id=sid,
        thread_id=uuid4(),
        occurred_at=datetime.now(UTC),
        payload={
            "progress_kind": "claude_print_stream",
            "seq": 11,
            "event": {
                "type": "stream_event",
                "parent_tool_use_id": "toolu_parent_agent",
                "event": {"type": "content_block_delta", "delta": {"type": "thinking_delta", "thinking": "subagent thought"}},
            },
        },
    )
    assert reasoning_step(sub_think_ev) is None


def test_fidelity_canary_flags_untyped_claude_console_delegation():
    from zerg.services.fidelity_canary import detect_workspace_anomalies

    bad = {
        "session": {
            "provider": "claude",
            "session_state": {
                "delegation": {
                    "state": "pending",
                    "source": "claude_console",
                    "count": 1,
                    "kinds": {"other": 1},
                    "items": [{"id": "a1", "kind": "other", "status": "running", "description": "Security review"}],
                },
                "presentation": {"primary": {"key": "delegated_work", "label": "1 task still running"}},
            },
        },
        "projection": {"items": []},
    }
    assert "delegation_untyped_console_items" in detect_workspace_anomalies(bad)

    good = {
        "session": {
            "provider": "claude",
            "session_state": {
                "delegation": {
                    "state": "pending",
                    "source": "claude_console",
                    "count": 1,
                    "kinds": {"subagent": 1},
                    "items": [{"id": "a1", "kind": "subagent", "status": "running", "description": "Security review"}],
                },
                "presentation": {"primary": {"key": "delegated_work", "label": "1 agent still running"}},
            },
        },
        "projection": {"items": []},
    }
    assert "delegation_untyped_console_items" not in detect_workspace_anomalies(good)

    # Also flags untyped `other` on claude_hook and deduplicates repeated polls of the same session.
    from zerg.services.fidelity_canary import FidelityCanary

    hook_bad = {
        "session": {
            "id": "sess-dedupe-1",
            "provider": "claude",
            "session_state": {
                "delegation": {
                    "state": "pending",
                    "source": "claude_hook",
                    "count": 1,
                    "kinds": {"other": 1},
                    "items": [{"id": "a1", "kind": "other", "status": "running", "description": "Untyped"}],
                },
            },
        },
        "projection": {"items": []},
    }
    canary = FidelityCanary()
    assert "delegation_untyped_console_items" in canary.observe_workspace(hook_bad)
    assert "delegation_untyped_console_items" in canary.observe_workspace(hook_bad)
    snap = canary.snapshot()
    assert len(snap) == 1
    assert snap[0]["count"] == 1


def test_cross_source_hook_preserves_console_monitors_and_picks_newer_progress():
    """Fresh claude_hook sync_agents must not drop live claude_console commands/monitors,
    must merge native_progress by newest observed_at, and must enrich recent_items too."""
    import json

    from zerg.services.session_state_facts_projector import _project_delegation

    now = datetime(2026, 12, 8, 0, 30, 0, tzinfo=UTC)
    console_at = now - timedelta(seconds=10)
    hook_at = now - timedelta(seconds=2)

    console_value = {
        "session_id": "sess-cross",
        "run_id": "run-1",
        "provider": "claude",
        "source": "claude_console",
        "authority_class": "provider_runtime",
        "observed_at": console_at.isoformat(),
        "valid_until": (now + timedelta(minutes=10)).isoformat(),
        "count": 2,
        "kinds": {"subagent": 1, "monitor": 1},
        "items": [
            {
                "id": "a1",
                "kind": "subagent",
                "status": "running",
                "description": "Security review",
                "agent_type": "general-purpose",
                "spawn_depth": 1,
                "native_progress": {
                    "observed_at": (now - timedelta(seconds=1)).isoformat(),
                    "status": "running",
                    "current_tool": "Grep",
                    "last_intent": "Check auth middleware",
                    "tokens": 42000,
                    "tool_count": 7,
                },
            },
            {
                "id": "mon-1",
                "kind": "monitor",
                "status": "running",
                "description": "Watch CI run",
            },
        ],
        "recent_items": [
            {
                "id": "a0",
                "kind": "subagent",
                "status": "completed",
                "description": "Initial scan",
                "agent_type": "Explore",
            }
        ],
    }
    hook_value = {
        "session_id": "sess-cross",
        "run_id": "run-1",
        "provider": "claude",
        "source": "claude_hook",
        "authority_class": "provider_runtime",
        "observed_at": hook_at.isoformat(),
        "valid_until": (now + timedelta(minutes=10)).isoformat(),
        "count": 1,
        "kinds": {"subagent": 1},
        "items": [
            {
                "id": "a1",
                "kind": "subagent",
                "status": "running",
                "description": "Security review",
                "native_progress": {
                    "observed_at": (now - timedelta(seconds=15)).isoformat(),
                    "status": "running",
                    "current_tool": "Read",
                    "tool_count": 2,
                },
            }
        ],
        "recent_items": [
            {
                "id": "a0",
                "kind": "other",
                "status": "completed",
                "description": "Initial scan",
            }
        ],
    }
    console_head = {
        "family": "delegation",
        "session_id": "sess-cross",
        "subject_key": "run:run-1",
        "source": "claude_console",
        "source_epoch": "run-1",
        "value_json": json.dumps(console_value),
    }
    hook_head = {
        "family": "delegation",
        "session_id": "sess-cross",
        "subject_key": "run:run-1",
        "source": "claude_hook",
        "source_epoch": "run-1",
        "value_json": json.dumps(hook_value),
    }

    projected = _project_delegation(
        (hook_head, hook_value, hook_at, hook_at + timedelta(minutes=10)),
        now=now,
        children={},
        heads=[console_head, hook_head],
    )
    assert projected.state == "pending"
    assert projected.count == 2
    by_id = {it.id: it for it in (projected.items or [])}
    assert set(by_id) == {"a1", "mon-1"}
    assert by_id["mon-1"].kind == "monitor"
    # Newer console progress wins over older hook progress.
    assert by_id["a1"].native_progress is not None
    assert by_id["a1"].native_progress.current_tool == "Grep"
    assert by_id["a1"].native_progress.tokens == 42000
    assert by_id["a1"].spawn_depth == 1
    # Recent items are enriched too (`other` -> `subagent`, `agent_type` filled).
    assert projected.recent_items is not None
    assert projected.recent_items[0].kind == "subagent"
    assert projected.recent_items[0].agent_type == "Explore"


def test_delegation_active_summary_excludes_terminal_and_labels_agent_kind():
    from zerg.catalogd.store import _delegation_active_summary
    from zerg.services.session_state_contract import SessionDelegationFacts
    from zerg.services.session_state_contract import _delegation_label

    count, kinds = _delegation_active_summary(
        [
            {"id": "a1", "kind": "subagent", "status": "running"},
            {"id": "a2", "kind": "subagent", "status": "completed"},
            {"id": "a3", "kind": "shell", "status": "failed"},
            {"id": "a4", "kind": "monitor", "status": "running", "internal": True},
        ]
    )
    assert count == 1
    assert kinds == {"subagent": 1}

    label = _delegation_label(
        SessionDelegationFacts(state="pending", count=3, kinds={"subagent": 2, "agent": 1}),
        blocked=False,
    )
    assert label == "3 agents still running"
