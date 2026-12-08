"""Tests for browser media reads and the removed legacy machine media routes."""

from __future__ import annotations

import hashlib
import os
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from types import SimpleNamespace

import pytest
from fastapi.testclient import TestClient

os.environ.setdefault("DATABASE_URL", "sqlite://")
os.environ.setdefault("TESTING", "1")

from zerg.auth.media_url_tokens import MEDIA_URL_TOKEN_PARAMETER
from zerg.auth.media_url_tokens import media_url_token
from zerg.database import Base
from zerg.database import get_db
from zerg.database import make_engine
from zerg.database import make_sessionmaker
from zerg.dependencies.agents_auth import require_single_tenant
from zerg.dependencies.agents_auth import verify_agents_token
from zerg.dependencies.browser_route_auth import get_current_browser_route_user
from zerg.dependencies.browser_route_auth import get_optional_browser_route_caller
from zerg.main import api_app
from zerg.routers import agents_storage_v2


def _setup_app(tmp_path, monkeypatch):
    db_path = tmp_path / "test_agents_media.db"
    blob_root = tmp_path / "media"
    monkeypatch.setenv("LONGHOUSE_MEDIA_BLOB_ROOT", str(blob_root))
    engine = make_engine(f"sqlite:///{db_path}")
    Base.metadata.create_all(bind=engine)
    factory = make_sessionmaker(engine)

    def _override_db():
        db = factory()
        try:
            yield db
        finally:
            db.close()

    api_app.dependency_overrides[get_db] = _override_db
    api_app.dependency_overrides[verify_agents_token] = lambda: SimpleNamespace(owner_id=1)
    api_app.dependency_overrides[require_single_tenant] = lambda: None
    api_app.dependency_overrides[get_current_browser_route_user] = lambda: SimpleNamespace(id=1)

    def _cleanup():
        api_app.dependency_overrides.pop(get_db, None)
        api_app.dependency_overrides.pop(verify_agents_token, None)
        api_app.dependency_overrides.pop(require_single_tenant, None)
        api_app.dependency_overrides.pop(get_current_browser_route_user, None)

    return factory, blob_root, _cleanup


class _BrowserMediaCatalog:
    """A catalog that answers the media manifest read the browser route needs."""

    def __init__(self, result):
        self._result = result

    async def call(self, method, params, *, timeout_seconds=None):
        assert method == "storage.media.read.v2"
        return self._result


def _browser_media_catalog(monkeypatch, result):
    monkeypatch.setattr(agents_storage_v2, "get_catalogd_client", lambda: _BrowserMediaCatalog(result))


def test_browser_media_read_denies_a_hash_the_store_does_not_authorize(tmp_path, monkeypatch):
    """A hash the store will not authorize is not-found, never a partial answer."""

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    client = TestClient(api_app)
    digest = hashlib.sha256(b"not-visible-to-this-owner").hexdigest()
    _browser_media_catalog(monkeypatch, {"found": False})

    try:
        denied = client.get(f"/media/{digest}/blob")
        assert denied.status_code == 404, denied.text
        assert denied.json()["detail"]["code"] == "media_not_found"
    finally:
        cleanup()


def test_browser_media_read_streams_the_verified_storage_v2_object(tmp_path, monkeypatch):
    """The browser reads the same store the engine uploaded to, bytes intact."""

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    client = TestClient(api_app)
    payload = b"\x89PNG\r\nvisible-browser-media"
    digest = "a" * 64
    _browser_media_catalog(
        monkeypatch,
        {
            "found": True,
            "media": {
                "media_hash": digest,
                "state": "present",
                "mime_type": "image/png",
                "byte_size": len(payload),
                "object_path": f"media/v2/sha256/aa/aa/{digest}.bin",
            },
        },
    )

    class _Pool:
        async def read_media(self, object_path, media_hash):
            assert media_hash == digest
            return SimpleNamespace(data=payload)

    monkeypatch.setattr(agents_storage_v2, "get_raw_object_worker_pool", lambda: _Pool())

    try:
        allowed = client.get(f"/media/{digest}/blob")
        assert allowed.status_code == 200, allowed.text
        assert allowed.content == payload
        assert allowed.headers["content-type"].startswith("image/png")
        assert allowed.headers["x-media-sha256"] == digest
        # Content-addressed bytes never change, so a client may keep them; the
        # directive stays private because the route is owner-scoped.
        assert allowed.headers["cache-control"] == "private, max-age=31536000, immutable"
        assert allowed.headers["etag"] == f'"{digest}"'

        head = client.head(f"/media/{digest}")
        assert head.status_code == 200, head.text
        assert head.headers["content-length"] == str(len(payload))
        assert head.headers["cache-control"] == "private, max-age=31536000, immutable"

        # Opened on its own, the image cannot become a document on this origin.
        for response in (allowed, head):
            assert response.headers["content-type"] == "image/png"
            assert response.headers["x-content-type-options"] == "nosniff"
            assert response.headers["content-security-policy"] == (
                "default-src 'none'; img-src 'self' data:; style-src 'unsafe-inline'; sandbox"
            )
            assert "content-disposition" not in response.headers
    finally:
        cleanup()


def test_browser_media_read_serves_a_stored_svg_as_a_download(tmp_path, monkeypatch):
    """Media stored before uploads were limited to raster images is never rendered inline."""

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    client = TestClient(api_app)
    payload = b'<svg xmlns="http://www.w3.org/2000/svg"><script>1</script></svg>'
    digest = "b" * 64
    _browser_media_catalog(
        monkeypatch,
        {
            "found": True,
            "media": {
                "media_hash": digest,
                "state": "present",
                "mime_type": "image/svg+xml",
                "byte_size": len(payload),
                "object_path": f"media/v2/sha256/bb/bb/{digest}.bin",
            },
        },
    )

    class _Pool:
        async def read_media(self, object_path, media_hash):
            return SimpleNamespace(data=payload)

    monkeypatch.setattr(agents_storage_v2, "get_raw_object_worker_pool", lambda: _Pool())

    try:
        fetched = client.get(f"/media/{digest}/blob")
        head = client.head(f"/media/{digest}")
        for response in (fetched, head):
            assert response.status_code == 200, response.text
            assert response.headers["content-type"] == "application/octet-stream"
            assert response.headers["content-disposition"] == "attachment"
            assert response.headers["x-content-type-options"] == "nosniff"
            assert "sandbox" in response.headers["content-security-policy"]
        assert fetched.content == payload
    finally:
        cleanup()


def test_browser_media_read_accepts_a_signed_url_without_ambient_credentials(tmp_path, monkeypatch):
    """A transcript image request cannot carry a header, so its URL carries one.

    The hosted iOS app authenticates with a bearer runtime token and holds no
    session cookie, so the WebView's ``<img>`` request arrives anonymous. Before
    served media URLs carried their own credential, every such request was a 401
    and every image rendered as "Media unavailable".
    """

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    client = TestClient(api_app)
    payload = b"\x89PNG\r\nwritten-into-a-transcript"
    digest = "a" * 64
    other_digest = "b" * 64
    _browser_media_catalog(
        monkeypatch,
        {
            "found": True,
            "media": {
                "media_hash": digest,
                "state": "present",
                "mime_type": "image/png",
                "byte_size": len(payload),
                "object_path": f"media/v2/sha256/aa/aa/{digest}.bin",
            },
        },
    )

    class _Pool:
        async def read_media(self, object_path, media_hash):
            return SimpleNamespace(data=payload)

    monkeypatch.setattr(agents_storage_v2, "get_raw_object_worker_pool", lambda: _Pool())
    # The page has no cookie and no bearer token: the signed URL is the only
    # thing that can authorize the bytes.
    api_app.dependency_overrides[get_optional_browser_route_caller] = lambda: None

    try:
        assert client.get(f"/media/{digest}/blob").status_code == 401

        signed = media_url_token(owner_id=1, sha256=digest)
        allowed = client.get(f"/media/{digest}/blob?{MEDIA_URL_TOKEN_PARAMETER}={signed}")
        assert allowed.status_code == 200, allowed.text
        assert allowed.content == payload

        # The credential names one blob, so it cannot fetch a sibling hash.
        assert client.get(f"/media/{other_digest}/blob?{MEDIA_URL_TOKEN_PARAMETER}={signed}").status_code == 401

        expired = media_url_token(
            owner_id=1,
            sha256=digest,
            now=datetime.now(timezone.utc) - timedelta(days=2),
        )
        assert client.get(f"/media/{digest}/blob?{MEDIA_URL_TOKEN_PARAMETER}={expired}").status_code == 401
    finally:
        api_app.dependency_overrides.pop(get_optional_browser_route_caller, None)
        cleanup()


def test_browser_media_read_keeps_a_signed_url_inside_its_owners_view(tmp_path, monkeypatch):
    """A URL credential names an owner and a blob, and the owner's view still decides.

    The signature is not a master key: it authorizes the reader as one owner, and
    the manifest read that resolves the bytes is scoped to that owner. A token
    minted for another owner must not reach this owner's blob.
    """

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    client = TestClient(api_app)
    digest = "c" * 64
    seen_owners = []

    class _OwnerScopedCatalog:
        async def call(self, method, params, *, timeout_seconds=None):
            assert method == "storage.media.read.v2"
            seen_owners.append(params["owner_id"])
            found = params["owner_id"] == "1"
            return {
                "found": found,
                "media": (
                    {
                        "media_hash": digest,
                        "state": "present",
                        "mime_type": "image/png",
                        "byte_size": 8,
                        "object_path": f"media/v2/sha256/cc/cc/{digest}.bin",
                    }
                    if found
                    else None
                ),
            }

    monkeypatch.setattr(agents_storage_v2, "get_catalogd_client", lambda: _OwnerScopedCatalog())

    class _Pool:
        async def read_media(self, object_path, media_hash):
            return SimpleNamespace(data=b"\x89PNG\r\nxx")

    monkeypatch.setattr(agents_storage_v2, "get_raw_object_worker_pool", lambda: _Pool())
    api_app.dependency_overrides[get_optional_browser_route_caller] = lambda: None

    try:
        own = media_url_token(owner_id=1, sha256=digest)
        assert client.get(f"/media/{digest}/blob?{MEDIA_URL_TOKEN_PARAMETER}={own}").status_code == 200

        other_owner = media_url_token(owner_id=2, sha256=digest)
        denied = client.get(f"/media/{digest}/blob?{MEDIA_URL_TOKEN_PARAMETER}={other_owner}")
        assert denied.status_code == 404, denied.text
        # Owner 2 was resolved and refused; the blob was never served for it.
        assert seen_owners == ["1", "2"]
    finally:
        api_app.dependency_overrides.pop(get_optional_browser_route_caller, None)
        cleanup()


# Event media-ref projection is covered by the storage-v2 workspace tests
# (`tests_lite/test_storage_v2_workspace.py`), where refs ride the session read
# and are placed on the event that owns their source line. The legacy
# claim/ref-by-event-id read path this file once exercised is gone.


@pytest.mark.parametrize(
    ("method", "path"),
    [
        ("POST", "/agents/media/claims"),
        ("PUT", f"/agents/media/{'a' * 64}"),
        ("GET", f"/agents/media/{'a' * 64}/blob"),
        ("HEAD", f"/agents/media/{'a' * 64}"),
    ],
)
def test_legacy_machine_media_routes_are_gone(tmp_path, monkeypatch, method, path):
    """Machine media goes through /api/agents/storage/v2/media only.

    The legacy upload stored up to 32 MiB per request outside storage
    admission and the tenant byte ceiling.
    """

    _factory, _blob_root, cleanup = _setup_app(tmp_path, monkeypatch)
    try:
        response = TestClient(api_app).request(method, path, content=b"\x89PNG\r\nlegacy", headers={"Content-Type": "image/png"})
        assert response.status_code in (404, 405)
    finally:
        cleanup()
