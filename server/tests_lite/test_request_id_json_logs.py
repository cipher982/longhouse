"""JSON log lines, the request id round trip, and its reach into catalogd."""

from __future__ import annotations

import io
import json
import logging
import re
from pathlib import Path
from uuid import uuid4

import pytest
from starlette.applications import Starlette
from starlette.responses import JSONResponse
from starlette.routing import Route
from starlette.testclient import TestClient

from zerg.catalogd.client import CatalogClient
from zerg.catalogd.protocol import CatalogRpcRequest
from zerg.catalogd.protocol import ProtocolError
from zerg.catalogd.protocol import decode_frame
from zerg.catalogd.protocol import encode_frame
from zerg.catalogd.server import CatalogDaemon
from zerg.logging_config import MAX_FIELD_CHARS
from zerg.logging_config import JsonFormatter
from zerg.logging_config import RequestContextFilter
from zerg.logging_config import resolve_log_format
from zerg.middleware.access_log import AccessLogMiddleware
from zerg.middleware.request_id import RequestIdMiddleware
from zerg.request_context import REQUEST_ID_HEADER
from zerg.request_context import current_request_id
from zerg.request_context import is_valid_request_id
from zerg.request_context import new_request_id
from zerg.request_context import reset_request_id
from zerg.request_context import set_request_id

UUID7 = re.compile(r"[0-9a-f]{8}-[0-9a-f]{4}-7[0-9a-f]{3}-[89ab][0-9a-f]{3}-[0-9a-f]{12}\Z")


@pytest.fixture
def json_lines():
    """Capture the root logger the way production emits it: JSON, filter stamped."""

    stream = io.StringIO()
    handler = logging.StreamHandler(stream)
    handler.setFormatter(JsonFormatter())
    handler.addFilter(RequestContextFilter())
    root = logging.getLogger()
    previous_level = root.level
    root.addHandler(handler)
    root.setLevel(logging.INFO)
    try:
        yield lambda: [json.loads(line) for line in stream.getvalue().splitlines()]
    finally:
        root.removeHandler(handler)
        root.setLevel(previous_level)


def test_json_line_has_core_fields_and_untruncated_ids(json_lines):
    long_id = "session-" + "a1b2c3d4" * 20  # 168 chars; the old formatter cut at 47
    logging.getLogger("zerg.example").info("hello %s", "world", extra={"session_id": long_id, "attempt": 3, "event": "demo", "tag": "t"})
    (line,) = json_lines()
    assert line["msg"] == "hello world"
    assert line["level"] == "INFO"
    assert line["logger"] == "zerg.example"
    assert re.fullmatch(r"\d{4}-\d\d-\d\dT\d\d:\d\d:\d\d\.\d{3}Z", line["ts"])
    assert line["session_id"] == long_id
    assert line["attempt"] == 3
    assert line["event"] == "demo"


def test_pathological_field_is_capped_with_marker_and_exception_is_exc(json_lines):
    try:
        raise RuntimeError("boom")
    except RuntimeError:
        logging.getLogger("zerg.example").error("failed", exc_info=True, extra={"blob": "x" * 50_000, "ts": "clash"})
    (line,) = json_lines()
    assert len(line["blob"]) == MAX_FIELD_CHARS
    assert line["truncated"] == ["blob"]
    assert "RuntimeError: boom" in line["exc"]
    assert line["x_ts"] == "clash"
    assert line["ts"].endswith("Z")


def test_log_format_defaults_to_json_off_a_tty_and_honours_the_setting(monkeypatch):
    class Tty:
        def isatty(self):
            return True

    monkeypatch.delenv("LONGHOUSE_LOG_FORMAT", raising=False)
    assert resolve_log_format(io.StringIO()) == "json"
    assert resolve_log_format(Tty()) == "text"
    monkeypatch.setenv("LONGHOUSE_LOG_FORMAT", "json")
    assert resolve_log_format(Tty()) == "json"
    monkeypatch.setenv("LONGHOUSE_LOG_FORMAT", "text")
    assert resolve_log_format(io.StringIO()) == "text"


def test_request_id_validation_and_uuid7_minting():
    minted = new_request_id()
    assert UUID7.fullmatch(minted)
    assert is_valid_request_id(minted)
    assert is_valid_request_id("engine-0123456789abcdef")
    for bad in ("", "short", "has space in it", "x" * 65, "bad\r\nheader: 1", None, 12345678):
        assert not is_valid_request_id(bad)


def _app() -> Starlette:
    log = logging.getLogger("zerg.test.handler")

    async def echo(request):
        log.info("handling", extra={"seen_request_id": current_request_id()})
        return JSONResponse({"request_id": current_request_id()})

    app = Starlette(routes=[Route("/api/things/{session_id}", echo)])
    app.add_middleware(AccessLogMiddleware)
    app.add_middleware(RequestIdMiddleware)
    return app


def test_request_id_round_trip_header_response_and_log_records(json_lines):
    client = TestClient(_app())
    incoming = "engine-" + uuid4().hex
    response = client.get("/api/things/abc", headers={REQUEST_ID_HEADER: incoming})
    assert response.headers[REQUEST_ID_HEADER] == incoming
    assert response.json() == {"request_id": incoming}
    lines = [line for line in json_lines() if line["logger"].startswith("zerg.")]
    assert len(lines) == 2
    assert {line["request_id"] for line in lines} == {incoming}
    access = next(line for line in lines if line.get("tag") == "access")
    assert access["method"] == "GET"
    assert access["path"] == "/api/things/abc"
    assert access["route"] == "/api/things/{session_id}"
    assert access["status"] == 200
    assert access["session_id"] == "abc"
    assert isinstance(access["duration_ms"], int)
    assert access["principal"] == "unattributed"


@pytest.mark.parametrize("bad", ["short", "has space in it", "x" * 200])
def test_invalid_or_missing_request_id_is_replaced_with_a_minted_uuid7(json_lines, bad):
    client = TestClient(_app())
    for headers in ({REQUEST_ID_HEADER: bad}, {}):
        response = client.get("/api/things/abc", headers=headers)
        minted = response.headers[REQUEST_ID_HEADER]
        assert UUID7.fullmatch(minted)
        assert response.json() == {"request_id": minted}
    ids = {line["request_id"] for line in json_lines() if line["logger"].startswith("zerg.")}
    assert len(ids) == 2 and bad not in ids


def test_catalog_envelope_carries_request_id_and_stays_optional():
    request = CatalogRpcRequest(id="a" * 32, method="ping.v2", deadline_mono_ns="1", params={}, request_id="engine-12345678")
    assert decode_frame(encode_frame(request)).request_id == "engine-12345678"
    bare = CatalogRpcRequest(id="a" * 32, method="ping.v2", deadline_mono_ns="1", params={})
    assert "request_id" not in bare.to_wire()
    assert decode_frame(encode_frame(bare)).request_id is None
    with pytest.raises(ProtocolError):
        encode_frame(CatalogRpcRequest(id="a" * 32, method="ping.v2", deadline_mono_ns="1", params={}, request_id="bad id"))


@pytest.fixture
def daemon_paths():
    root = Path("/tmp") / f"lhcd-{uuid4().hex[:12]}"
    root.mkdir(mode=0o700)
    yield root / "live.db", root / "catalogd.sock"
    for path in root.iterdir():
        path.unlink(missing_ok=True)
    root.rmdir()


@pytest.mark.asyncio
async def test_request_id_reaches_catalogd_writer_hold_warning(daemon_paths, monkeypatch, json_lines):
    """A real catalogd: the slow-writer warning carries the id of the request that caused it."""

    monkeypatch.setenv("CATALOGD_WRITER_SLOW_MS", "0")
    database_path, socket_path = daemon_paths
    daemon = CatalogDaemon(database_path=database_path, socket_path=socket_path)
    await daemon.start()
    client = CatalogClient(socket_path)
    request_id = new_request_id()
    token = set_request_id(request_id)
    try:
        await client.call(
            "auth.device.create.v2",
            {"owner_id": 7, "token_id": "00000000-0000-4000-8000-000000000001", "device_id": "cinder", "token_hash": "a" * 64},
        )
    finally:
        reset_request_id(token)
        await client.close()
        await daemon.close()
    held = [line for line in json_lines() if line.get("event") == "catalogd_writer_held" and line["op"] == "create_device"]
    assert held, "the writer-hold warning did not fire"
    assert {line["request_id"] for line in held} == {request_id}
    assert held[0]["op"] and "queue_wait_ms" in held[0] and "exec_ms" in held[0]


def test_head_limit_warning_is_rate_limited_per_session_but_always_counted(caplog):
    from zerg.services import live_catalog_timeline as timeline

    timeline._head_limit_last_logged.clear()
    row = {"heads_truncated": True, "facts": {"catalog": {"session_id": "s-1"}}}
    with caplog.at_level(logging.WARNING, logger="zerg.services.live_catalog_timeline"):
        for _ in range(5):
            assert timeline._bounded_heads(row, surface="timeline") == []
        timeline._bounded_heads({**row, "facts": {"catalog": {"session_id": "s-2"}}}, surface="detail")
    warned = [r for r in caplog.records if "shadow_fact_head_limit_exceeded" in r.getMessage()]
    assert [r.session_id for r in warned] == ["s-1", "s-2"]
