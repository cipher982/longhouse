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
