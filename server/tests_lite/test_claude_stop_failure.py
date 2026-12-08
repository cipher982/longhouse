"""A turn Claude failed without writing it to its transcript still shows as a failure.

Claude fires its StopFailure hook instead of Stop when a turn ends on an API
error, and for a rejected key or sign-in that hook is the only record: the
transcript holds the prompt and nothing after it. The hook's presence carries
the failure; the session must headline it and the timeline must show Claude's
words, never "Done".
"""

from __future__ import annotations

from datetime import UTC
from datetime import datetime
from datetime import timedelta

from tests_lite.live_catalog_harness import live_catalog as live_catalog
from tests_lite.live_catalog_harness import live_catalog_client as live_catalog_client

DEVICE_ID = "cinder"


def _post_failure(client, token: str, session_id, at: datetime, *, error: str, error_type: str):
    response = client.post(
        "/agents/presence",
        headers={"X-Agents-Token": token},
        json={
            "session_id": str(session_id),
            "provider": "claude",
            "state": "idle",
            "occurred_at": at.isoformat(),
            "provider_failure": {"error": error, "error_type": error_type, "observed_at": at.isoformat()},
        },
    )
    assert response.status_code == 204, response.text


def _workspace(client, live, *, owner: int, email: str, session_id) -> dict:
    cookies = {"longhouse_session": live.browser_cookie(owner_id=owner, email=email)}
    response = client.get(f"/timeline/sessions/{session_id}/workspace", cookies=cookies)
    assert response.status_code == 200, response.text
    return response.json()


def _notices(workspace: dict) -> list[dict]:
    return [item["event"] for item in workspace["projection"]["items"] if (item.get("event") or {}).get("api_error")]


def test_a_turn_claude_failed_by_hook_alone_shows_the_failure_in_its_words(live_catalog, live_catalog_client):
    email = "claude-stop-failure@example.test"
    owner = live_catalog.create_user(email)
    token = live_catalog.create_device_token(owner_id=owner, device_id=DEVICE_ID)
    started = datetime.now(UTC).replace(microsecond=0) - timedelta(minutes=5)
    seeded = live_catalog.commit_session(
        owner_id=owner,
        provider="claude",
        device_id=DEVICE_ID,
        texts=("are you there",),
        now=started,
    )
    session_id = seeded.session_id
    failed_at = datetime.now(UTC).replace(microsecond=0) + timedelta(seconds=1)
    _post_failure(
        live_catalog_client,
        token,
        session_id,
        failed_at,
        error="API Error: 401 Invalid bearer token",
        error_type="authentication_failed",
    )

    workspace = _workspace(live_catalog_client, live_catalog, owner=owner, email=email, session_id=session_id)
    notices = _notices(workspace)
    assert len(notices) == 1, [
        (item.get("timestamp"), (item.get("event") or {}).get("content_text")) for item in workspace["projection"]["items"]
    ]
    assert notices[0]["content_text"] == "Sign-in needed: API Error: 401 Invalid bearer token"
    assert notices[0]["api_error"]["failure_class"] == "auth"
    primary = workspace["session"]["session_state"]["presentation"]["primary"]
    assert (primary["key"], primary["label"]) == ("provider_auth_required", "Provider authentication required"), primary

    # The same failure posted twice (a retried outbox file) is one row; a later
    # failure is a second one, and it is what the session headlines.
    _post_failure(
        live_catalog_client,
        token,
        session_id,
        failed_at,
        error="API Error: 401 Invalid bearer token",
        error_type="authentication_failed",
    )
    _post_failure(
        live_catalog_client,
        token,
        session_id,
        failed_at + timedelta(seconds=40),
        error="API Error: Rate limit reached",
        error_type="rate_limit",
    )
    workspace = _workspace(live_catalog_client, live_catalog, owner=owner, email=email, session_id=session_id)
    assert [notice["api_error"]["failure_class"] for notice in _notices(workspace)] == ["auth", "rate_limit"]
    primary = workspace["session"]["session_state"]["presentation"]["primary"]
    assert (primary["key"], primary["label"]) == ("provider_error", "Rate limited"), primary
