"""CatalogReadError on a user read route answers 503 with Retry-After."""

from zerg.routers.backpressure import catalog_read_unavailable
from zerg.services.catalog_read_gateway import CatalogReadError


def test_catalog_unavailable_is_retryable_with_retry_after():
    exc = catalog_read_unavailable(CatalogReadError("catalog_unavailable", "restarting"))
    assert exc.status_code == 503
    assert exc.headers == {"Retry-After": "5"}
    assert exc.detail == {"code": "catalog_unavailable", "message": "restarting", "retryable": True}


def test_other_catalog_errors_carry_retry_after_but_are_not_marked_retryable():
    exc = catalog_read_unavailable(CatalogReadError("invalid_catalog_snapshot", "bad"))
    assert exc.status_code == 503
    assert exc.headers == {"Retry-After": "5"}
    assert exc.detail["retryable"] is False


def test_read_lane_backpressure_is_marked_retryable():
    for code in ("resource_exhausted", "deadline_exceeded", "admission_closed"):
        exc = catalog_read_unavailable(CatalogReadError(code, "busy"))
        assert exc.status_code == 503
        assert exc.detail["retryable"] is True, code


def _app_raising(exc: Exception):
    from fastapi import FastAPI

    from zerg.routers.backpressure import install_catalog_error_handlers

    app = FastAPI()
    install_catalog_error_handlers(app)

    @app.post("/send")
    async def send():
        raise exc

    return app


def _remote(code: str, *, retryable: bool, retry_after_ms: int | None = None):
    from types import SimpleNamespace

    from zerg.catalogd.client import CatalogRemoteError

    return CatalogRemoteError(
        SimpleNamespace(code=code, message=f"{code} message", retryable=retryable, retry_after_ms=retry_after_ms, details=None)
    )


def test_escaped_catalog_unavailable_is_a_typed_retryable_503_not_a_500():
    """A send whose catalog read timed out used to escape as a plain-text 500,
    which the web app showed as "Not sent" with Retry (david010, 2026-12-09)."""
    from fastapi.testclient import TestClient

    from zerg.catalogd.client import CatalogUnavailable

    client = TestClient(
        _app_raising(CatalogUnavailable("catalogd deadline exceeded for x", outcome_unknown=True)), raise_server_exceptions=False
    )
    response = client.post("/send")
    assert response.status_code == 503
    assert response.headers["retry-after"] == "5"
    body = response.json()
    assert body["retryable"] is True and body["outcome_unknown"] is True
    assert isinstance(body["detail"], str)
    # Uncoded on purpose: both apps already re-send an uncoded 503 under the same request ID.
    assert "code" not in body


def test_retryable_catalog_remote_error_follows_its_retry_hint():
    from fastapi.testclient import TestClient

    client = TestClient(_app_raising(_remote("resource_exhausted", retryable=True, retry_after_ms=25)), raise_server_exceptions=False)
    response = client.post("/send")
    assert response.status_code == 503
    assert response.headers["retry-after"] == "1"
    assert response.json()["retryable"] is True
    assert response.json()["outcome_unknown"] is False


def test_non_retryable_catalog_remote_error_stays_a_server_error():
    from fastapi.testclient import TestClient

    client = TestClient(_app_raising(_remote("internal", retryable=False)), raise_server_exceptions=False)
    assert client.post("/send").status_code == 500


def test_api_app_installs_the_catalog_error_handlers():
    import os

    from cryptography.fernet import Fernet

    os.environ.setdefault("DATABASE_URL", "sqlite://")
    os.environ.setdefault("TESTING", "1")
    os.environ.setdefault("FERNET_SECRET", Fernet.generate_key().decode())

    from zerg.catalogd.client import CatalogRemoteError
    from zerg.catalogd.client import CatalogUnavailable
    from zerg.main import api_app

    assert CatalogUnavailable in api_app.exception_handlers
    assert CatalogRemoteError in api_app.exception_handlers
