"""The steer cell's ``freed_diagnosis`` records what the host believed about the turn, not just transcript activity."""

from __future__ import annotations

import json
from pathlib import Path

from zerg.qa import terminal_truth_steer as steer
from zerg.routers.session_chat import QueuedInputSummary
from zerg.services.session_state_contract import SessionStateFacts
from zerg.services.session_views import SessionResponse

SID = "00000000-0000-4000-8000-00000000abcd"


class FakeApi:
    """Serves the browser detail route the way the server does; the machine route carries no runtime state."""

    def __init__(self) -> None:
        self.calls: list[tuple[str, bool]] = []

    def get(self, path: str, *, browser: bool = False, timeout: float = 10) -> tuple[int, str]:
        self.calls.append((path, browser))
        if path == f"/api/timeline/sessions/{SID}" and browser:
            return 200, json.dumps(
                {
                    "id": SID,
                    "status": "working",
                    "runtime_phase": "running",
                    "display_phase": "Running tool",
                    "last_activity_at": "2026-11-28T00:00:00Z",
                    "timeline_card": {"tone": "busy"},
                    "session_state": {
                        "turn": {"active": True, "active_call_count": 1},
                        "run": {"state": "active"},
                        "presentation": {"primary": "running_tool"},
                        "transcript": {"event_count": 5},
                    },
                }
            )
        if path == f"/api/agents/sessions/{SID}":
            return 200, json.dumps({"id": SID, "last_activity_at": "2026-11-28T00:00:00Z"})
        if path == f"/api/sessions/{SID}/inputs" and browser:
            return 200, json.dumps(
                [
                    {
                        "text": "after the steer",
                        "intent": "auto",
                        "status": "queued",
                        "disposition": "accepted",
                        "delivery_status": "queued",
                        "turn": None,
                        "attachments": [],
                    },
                    {
                        "text": "the steer",
                        "intent": "steer",
                        "status": "delivered",
                        "disposition": "accepted",
                        "delivery_status": "delivered",
                        "turn": {"turn_id": "t1", "state": "active"},
                    },
                ]
            )
        return 404, "{}"


def test_freed_diagnosis_carries_runtime_phase_and_turn_state() -> None:
    api = FakeApi()
    view = steer.host_view(api, SID)  # type: ignore[arg-type]

    assert (f"/api/timeline/sessions/{SID}", True) in api.calls
    assert view["session"]["runtime_phase"] == "running"
    assert view["session"]["display_phase"] == "Running tool"
    assert view["session"]["status"] == "working"
    assert view["session_state"]["turn"] == {"active": True, "active_call_count": 1}
    assert view["session_state"]["presentation"] == {"primary": "running_tool"}
    assert "transcript" not in view["session_state"]
    assert "timeline_card" not in view["session"]

    queued, delivered = view["inputs"]
    assert queued["disposition"] == "accepted" and queued["turn"] is None
    assert delivered["turn"] == {"turn_id": "t1", "state": "active"}


def test_diagnosis_keys_exist_on_the_served_shapes() -> None:
    """A renamed field fails here instead of silently dumping null on the next CI flake."""

    assert set(steer.HOST_VIEW_SESSION_KEYS) <= set(SessionResponse.model_fields)
    assert set(steer.HOST_VIEW_STATE_KEYS) <= set(SessionStateFacts.model_fields)
    assert set(steer.HOST_VIEW_INPUT_KEYS) <= set(QueuedInputSummary.model_fields)


def test_cursor_helm_steer_runs_on_the_fake_and_console_says_why_not() -> None:
    from zerg.qa.terminal_truth_providers import FAKE_PROVIDERS
    from zerg.qa.terminal_truth_steer import plan_steer_cell
    from zerg.qa.terminal_truth_verdicts import CellSpec

    helm = plan_steer_cell(CellSpec("cursor", "helm", "steer"))
    assert not helm.not_measured and [t["id"].split(":")[-1] for t in helm.turns] == ["end", "settled", "steered", "closed", "first"]
    console = plan_steer_cell(CellSpec("cursor", "console", "steer"))
    assert console.not_measured and "--print" in console.not_measured and not console.turns
    assert Path(FAKE_PROVIDERS["cursor"].binary).name == "cursor-agent"


def test_a_steer_is_joined_only_when_the_earliest_request_with_the_first_message_carries_it(tmp_path, monkeypatch) -> None:
    from zerg.qa.terminal_truth_steer import plan_steer_cell
    from zerg.qa.terminal_truth_steer import steer_joined_first
    from zerg.qa.terminal_truth_verdicts import CellSpec

    plan = plan_steer_cell(CellSpec("pi", "console", "steer_early"))
    monkeypatch.setenv("TT_DUMP_REQUESTS_DIR", str(tmp_path))

    def request(name: str, *texts: str) -> None:
        (tmp_path / f"{name}.json").write_text(json.dumps({"payload": {"messages": [{"content": t} for t in texts]}}))

    request("1-title", "name this session")
    assert not steer_joined_first(plan)
    # Delivered after the tool: the first request has only the first message, later ones repeat it with the steer.
    request("2-first", plan.first)
    request("3-steered", plan.first, "tool output", plan.steer)
    assert not steer_joined_first(plan)
    for path in tmp_path.glob("[23]-*.json"):
        path.unlink()
    # Joined: the provider took the steer before its first model call.
    request("2-joined", plan.first, plan.steer)
    assert steer_joined_first(plan)
