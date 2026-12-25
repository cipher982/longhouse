"""`live_session_toolkit`: evidence writes, session retirement and the secret list."""

from __future__ import annotations

import io
import json
import pathlib

import pytest

from zerg.qa import live_session_toolkit


def test_toolkit_write_json_replaces_atomically(tmp_path: pathlib.Path) -> None:
    target = tmp_path / "evidence.json"
    target.write_text('{"stale": true}')

    live_session_toolkit.write_json(target, {"fresh": True})

    assert target.read_text(encoding="utf-8") == '{\n  "fresh": true\n}\n'
    assert [p.name for p in tmp_path.iterdir()] == ["evidence.json"]


def test_qualification_session_retirement_paginates_served_inventory(monkeypatch: pytest.MonkeyPatch) -> None:
    responses = iter(
        [
            {"hidden": True},
            {"sessions": [{"id": "other-1"}, {"id": "other-2"}], "total": 3},
            {"sessions": [{"id": "other-3"}], "total": 3},
        ]
    )
    requests: list[tuple[str, str]] = []

    class Response:
        def __init__(self, payload: dict[str, object]) -> None:
            self._payload = payload

        def __enter__(self) -> Response:
            return self

        def __exit__(self, *_args: object) -> None:
            return None

        def read(self) -> bytes:
            return json.dumps(self._payload).encode("utf-8")

    def opener(request: object, *, timeout: float) -> Response:
        del timeout
        requests.append((request.get_method(), request.full_url))  # type: ignore[attr-defined]
        return Response(next(responses))

    monkeypatch.setattr(live_session_toolkit.urllib.request, "urlopen", opener)

    receipt = live_session_toolkit.retire_qualification_session(
        "http://runtime.example",
        "agents-token",
        "session-1",
        provider="pi",
        project="provider-console-pi",
    )

    assert receipt["status"] == "pass"
    assert receipt["hidden"] is True
    assert receipt["archived"] is True
    assert receipt["present_in_served_inventory"] is False
    assert receipt["served_inventory_total"] == 3
    assert requests[0][0] == "PATCH"
    assert requests[0][1].endswith("/api/agents/sessions/session-1/preferences")
    assert "offset=0" in requests[1][1]
    assert "offset=2" in requests[2][1]


def test_qualification_session_retirement_retries_transient_action_failure(monkeypatch: pytest.MonkeyPatch) -> None:
    calls: list[tuple[str, str, dict[str, object]]] = []
    responses = iter(
        [
            RuntimeError("PATCH /api/agents/sessions/session-1/preferences returned HTTP 503: busy"),
            {"hidden": True},
        ]
    )

    def request(method: str, path: str, payload: dict[str, object]) -> dict[str, object]:
        calls.append((method, path, payload))
        response = next(responses)
        if isinstance(response, Exception):
            raise response
        return response

    monkeypatch.setattr(live_session_toolkit.time, "sleep", lambda _seconds: None)

    hidden, retries = live_session_toolkit._retirement_action_request(
        request,
        "PATCH",
        "/api/agents/sessions/session-1/preferences",
        {"hidden": True},
        retry_count=0,
        transient_errors=[],
    )

    assert hidden == {"hidden": True}
    assert retries == 1
    assert len(calls) == 2


def test_qualification_session_retirement_retries_transient_inventory_failure(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    transient = live_session_toolkit.urllib.error.HTTPError(
        "http://runtime.example/api/agents/sessions",
        503,
        "busy",
        {},
        io.BytesIO(b'{"detail": "busy"}'),
    )
    responses = iter(
        [
            {"hidden": True},
            transient,
            {"sessions": [], "total": 0},
        ]
    )
    requests: list[tuple[str, str]] = []

    class Response:
        def __init__(self, payload: dict[str, object]) -> None:
            self._payload = payload

        def __enter__(self) -> Response:
            return self

        def __exit__(self, *_args: object) -> None:
            return None

        def read(self) -> bytes:
            return json.dumps(self._payload).encode("utf-8")

    def opener(request: object, *, timeout: float) -> Response:
        del timeout
        requests.append((request.get_method(), request.full_url))  # type: ignore[attr-defined]
        value = next(responses)
        if isinstance(value, Exception):
            raise value
        return Response(value)

    monkeypatch.setattr(live_session_toolkit.urllib.request, "urlopen", opener)
    monkeypatch.setattr(live_session_toolkit.time, "sleep", lambda _seconds: None)

    receipt = live_session_toolkit.retire_qualification_session(
        "http://runtime.example",
        "agents-token",
        "session-1",
        provider="omp",
    )

    assert receipt["status"] == "pass"
    assert receipt["served_inventory_retry_count"] == 1
    assert receipt["served_inventory_transient_errors"] == ["HTTP 503"]
    assert requests[1][0] == "GET"
    assert requests[2][0] == "GET"


def test_qualification_secrets_include_provider_specific_live_keys() -> None:
    secrets = live_session_toolkit.qualification_secrets(
        {
            "PI_OPENROUTER_API_KEY": "pi-secret",
            "OMP_OPENROUTER_API_KEY": "omp-secret",
        },
        "agents-token",
    )

    assert {"pi-secret", "omp-secret", "agents-token"} <= set(secrets)
