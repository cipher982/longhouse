#!/usr/bin/env python3
"""The OCI registry client: exact-image label inspection and blob downloads that survive bad connections."""

from __future__ import annotations

import contextlib
import hashlib
import http.server
import io
import json
import sys
import threading
import time
from pathlib import Path
from typing import Any
from urllib.request import Request

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ops"))
import oci_registry  # noqa: E402


SOURCE_SHA = "0123456789abcdef0123456789abcdef01234567"


def _digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def _descriptor(data: bytes, media_type: str) -> dict[str, Any]:
    return {"mediaType": media_type, "digest": _digest(data), "size": len(data)}


class FakeRegistry:
    def __init__(self, manifests: dict[str, tuple[bytes, str]], blobs: dict[str, bytes]) -> None:
        self.manifests = manifests
        self.blobs = blobs
        self.fetches = 0

    def fetch_manifest(self, digest: str) -> tuple[bytes, str]:
        self.fetches += 1
        return self.manifests[digest]

    def fetch_blob(self, digest: str, size: int | None = None) -> bytes:
        self.fetches += 1
        assert size == len(self.blobs[digest]), "callers pass the descriptor size"
        return self.blobs[digest]


def _fixture() -> tuple[FakeRegistry, str]:
    config = (
        b'{"architecture":"amd64","config":{"Labels":{"org.opencontainers.image.revision":"0123456789abcdef0123456789abcdef01234567",'
        b'"org.longhouse.catalog-schema.version":"5","org.longhouse.catalog-schema.min-reader":"5","org.longhouse.catalog-schema.max-reader":"5"}},'
        b'"os":"linux","rootfs":{"type":"layers","diff_ids":[]}}'
    )
    layer = b"layer bytes"
    config_ref = _descriptor(config, "application/vnd.oci.image.config.v1+json")
    layer_ref = _descriptor(layer, "application/vnd.oci.image.layer.v1.tar+gzip")
    manifest_value = {
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": config_ref,
        "layers": [layer_ref],
    }
    manifest = json.dumps(manifest_value, sort_keys=True, separators=(",", ":")).encode()
    root = _digest(manifest)
    registry = FakeRegistry(
        manifests={root: (manifest, manifest_value["mediaType"])},
        blobs={config_ref["digest"]: config, layer_ref["digest"]: layer},
    )
    return registry, root


def test_inspect_runtime_schema_reads_exact_image_config_labels() -> None:
    registry, root = _fixture()
    assert oci_registry.inspect_runtime_schema(registry=registry, image_digest=root) == {
        "image_digest": root,
        "source_sha": SOURCE_SHA,
        "schema_version": 5,
        "schema_min_reader": 5,
        "schema_max_reader": 5,
    }


def test_inspect_runtime_schema_rejects_missing_labels_with_bootstrap_error() -> None:
    registry, root = _fixture()
    manifest_data, _ = registry.manifests[root]
    manifest = json.loads(manifest_data)
    config = json.loads(registry.blobs[manifest["config"]["digest"]])
    config["config"]["Labels"].pop("org.longhouse.catalog-schema.version")
    missing_schema = json.dumps(config, sort_keys=True, separators=(",", ":")).encode()
    config_ref = _descriptor(missing_schema, "application/vnd.oci.image.config.v1+json")
    manifest["config"] = config_ref
    missing_manifest = json.dumps(manifest, sort_keys=True, separators=(",", ":")).encode()
    missing_root = _digest(missing_manifest)
    missing_registry = FakeRegistry(
        manifests={missing_root: (missing_manifest, manifest["mediaType"])},
        blobs={config_ref["digest"]: missing_schema},
    )
    try:
        oci_registry.inspect_runtime_schema(
            registry=missing_registry, image_digest=missing_root
        )
    except oci_registry.RegistryError as exc:
        assert "bootstrap" in str(exc)
    else:
        raise AssertionError("image without schema labels was accepted")

def test_inspect_command_prints_the_labels_as_json() -> None:
    # The deploy helper (scripts/lib/hosted-instance.sh) and the control plane's stranger run parse this stdout.
    registry, root = _fixture()
    registry.image_digest = root  # type: ignore[attr-defined]
    real_client = oci_registry.RegistryClient
    oci_registry.RegistryClient = lambda image, **_credentials: registry  # type: ignore[assignment,misc]
    try:
        out = io.StringIO()
        with contextlib.redirect_stdout(out):
            code = oci_registry.main(["inspect", "--image", f"ghcr.io/cipher982/longhouse-runtime@{root}"])
    finally:
        oci_registry.RegistryClient = real_client  # type: ignore[misc]
    assert code == 0
    assert json.loads(out.getvalue()) == {
        "image_digest": root,
        "source_sha": SOURCE_SHA,
        "schema_version": 5,
        "schema_min_reader": 5,
        "schema_max_reader": 5,
    }
    err = io.StringIO()
    with contextlib.redirect_stderr(err):
        assert oci_registry.main(["inspect", "--image", "ghcr.io/cipher982/longhouse-runtime:latest"]) == 1
    assert "oci-registry: ERROR: registry image reference must be digest-qualified" in err.getvalue()


def test_registry_reference_must_be_digest_qualified() -> None:
    try:
        oci_registry.RegistryClient("ghcr.io/cipher982/longhouse-runtime:latest")
    except oci_registry.RegistryError:
        pass
    else:
        raise AssertionError("tag-only registry reference was accepted")


def test_registry_redirect_uses_destination_authority_without_credentials() -> None:
    request = Request(
        "https://ghcr.io/v2/owner/image/blobs/sha256:example",
        headers={"Authorization": "Bearer intentionally-not-a-credential", "Range": "bytes=1024-"},
    )
    request.add_unredirected_header("Host", "ghcr.io")
    redirected = oci_registry._SafeRedirectHandler(("https", "ghcr.io")).redirect_request(
        request, None, 307, "Temporary Redirect", {}, "https://pkg-containers.githubusercontent.com/blob"
    )
    assert redirected.host == "pkg-containers.githubusercontent.com"
    assert redirected.get_header("Host") is None
    assert redirected.get_header("Authorization") is None
    # a resumed blob request keeps its byte range on the CDN hop
    assert redirected.get_header("Range") == "bytes=1024-"


BLOB = bytes(range(256)) * 800  # 200 KiB
BLOB_DIGEST = _digest(BLOB)


class _BlobServer:
    """A plain-HTTP registry on 127.0.0.1 that serves one blob, one scripted response per connection.

    Each plan is a dict of `_serve_blob` options; once the plans run out the blob is served whole.
    """

    def __init__(self, plans: list[dict[str, Any]]) -> None:
        self.plans = list(plans)
        self.requests: list[dict[str, str | None]] = []
        self.token_requests = 0
        owner = self

        class Handler(http.server.BaseHTTPRequestHandler):
            protocol_version = "HTTP/1.1"

            def log_message(self, *args: Any) -> None:
                pass

            def do_GET(self) -> None:
                if self.path.startswith("/token"):
                    owner.token_requests += 1
                    body = json.dumps({"token": f"token-{owner.token_requests}"}).encode()
                    self.send_response(200)
                    self.send_header("Content-Length", str(len(body)))
                    self.end_headers()
                    self.wfile.write(body)
                    return
                owner.requests.append({"range": self.headers.get("Range"), "auth": self.headers.get("Authorization")})
                if not self.path.endswith(f"/v2/owner/image/blobs/{BLOB_DIGEST}"):
                    self.send_response(404)
                    self.send_header("Content-Length", "0")
                    self.end_headers()
                    return
                _serve_blob(self, owner.origin, **(owner.plans.pop(0) if owner.plans else {}))

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.origin = f"http://127.0.0.1:{self.server.server_address[1]}"
        self.thread = threading.Thread(target=self.server.serve_forever, kwargs={"poll_interval": 0.05}, daemon=True)

    def __enter__(self) -> "_BlobServer":
        self.thread.start()
        return self

    def __exit__(self, *exc: Any) -> None:
        self.server.shutdown()
        self.server.server_close()

    def client(self) -> Any:
        return oci_registry.RegistryClient(f"{self.origin}/owner/image@{BLOB_DIGEST}")


def _serve_blob(
    handler: http.server.BaseHTTPRequestHandler,
    origin: str,
    *,
    honor_range: bool = True,
    send: int | None = None,
    corrupt: bool = False,
    trickle: float = 0.0,
    stall: float = 0.0,
    challenge: bool = False,
) -> None:
    """Answer one blob request; `send` cuts the body short, `trickle` sleeps per 1 KiB, `stall` holds before closing."""
    if challenge:
        handler.send_response(401)
        handler.send_header("WWW-Authenticate", f'Bearer realm="{origin}/token",service="test",scope="repository:owner/image:pull"')
        handler.send_header("Content-Length", "0")
        handler.end_headers()
        return
    body = bytearray(BLOB)
    if corrupt:
        body[100] ^= 0xFF
    start = 0
    requested = handler.headers.get("Range")
    if requested and honor_range:
        start = int(requested.removeprefix("bytes=").removesuffix("-"))
        handler.send_response(206)
        handler.send_header("Content-Range", f"bytes {start}-{len(body) - 1}/{len(body)}")
    else:
        handler.send_response(200)
    part = bytes(body[start:])
    handler.send_header("Content-Length", str(len(part)))
    handler.end_headers()
    part = part if send is None else part[:send]
    try:
        if trickle:
            for offset in range(0, len(part), 1024):
                handler.wfile.write(part[offset : offset + 1024])
                handler.wfile.flush()
                time.sleep(trickle)
        else:
            handler.wfile.write(part)
            handler.wfile.flush()
        if stall:
            time.sleep(stall)
    except (BrokenPipeError, ConnectionResetError):
        pass
    handler.close_connection = True


class _patched:
    """Shrink the download thresholds for a test and record progress notes instead of printing them."""

    def __init__(self, **values: Any) -> None:
        self.values = {"_sleep": lambda _seconds: None, **values}
        self.notes: list[str] = []

    def __enter__(self) -> "_patched":
        self.saved = {name: getattr(oci_registry, name) for name in [*self.values, "_log"]}
        for name, value in self.values.items():
            setattr(oci_registry, name, value)
        oci_registry._log = self.notes.append
        return self

    def __exit__(self, *exc: Any) -> None:
        for name, value in self.saved.items():
            setattr(oci_registry, name, value)


def _fetch(server: _BlobServer, size: int | None = len(BLOB)) -> bytes:
    payload = server.client().fetch_blob(BLOB_DIGEST, size)
    try:
        return payload.read()
    finally:
        payload.close()


def test_truncated_blob_resumes_with_range_and_keeps_received_bytes() -> None:
    # no size from the caller: Content-Length tells a short body from a corrupt one
    with _patched(), _BlobServer([{"send": 10_000}, {"send": 50_000}]) as server:
        assert _fetch(server, size=None) == BLOB
    assert [r["range"] for r in server.requests] == [None, "bytes=10000-", "bytes=60000-"]


def test_server_that_ignores_range_starts_over_from_its_full_body() -> None:
    with _patched(), _BlobServer([{"send": 10_000}, {"honor_range": False}]) as server:
        assert _fetch(server) == BLOB
    assert [r["range"] for r in server.requests] == [None, "bytes=10000-"]


def test_corrupt_body_starts_over_with_a_fresh_hash() -> None:
    # a corrupt prefix is only caught at full size, after a resume appended to it
    with _patched(), _BlobServer([{"corrupt": True, "send": 10_000}, {}, {}]) as server:
        assert _fetch(server) == BLOB
    assert [r["range"] for r in server.requests] == [None, "bytes=10000-", None]


def test_slow_connection_is_dropped_and_resumed_on_a_new_one() -> None:
    limits = {"_BLOB_SLOW_WINDOW_S": 0.3, "_BLOB_SLOW_MIN_BYTES": 64 * 1024, "_BLOB_SLOW_MIN_REMAINING": 0}
    with _patched(**limits) as patch, _BlobServer([{"trickle": 0.02}]) as server:
        started = time.monotonic()
        assert _fetch(server) == BLOB
        assert time.monotonic() - started < 3, "a 200 KiB trickle at 50 KiB/s would take 4 s"
    first, second = server.requests
    assert first["range"] is None and second["range"] is not None
    assert int(second["range"].removeprefix("bytes=").removesuffix("-")) > 0, "bytes from the slow connection were kept"
    assert any("slow connection" in note for note in patch.notes)


def test_stalled_connection_times_out_and_resumes() -> None:
    with _patched(_HTTP_TIMEOUT_S=0.3) as patch, _BlobServer([{"send": 10_000, "stall": 3}]) as server:
        assert _fetch(server) == BLOB
    assert [r["range"] for r in server.requests] == [None, "bytes=10000-"]
    assert any("connection broke" in note for note in patch.notes)


def test_attempt_and_time_limits_fail_with_a_clear_error() -> None:
    with _patched(_BLOB_MAX_CONNECTIONS=3), _BlobServer([{"corrupt": True}] * 5) as server:
        try:
            _fetch(server)
        except oci_registry.RegistryError as exc:
            assert "after 3 connections" in str(exc) and "did not match the digest" in str(exc), exc
        else:
            raise AssertionError("a blob that never verifies was accepted")
    assert len(server.requests) == 3
    with _patched(_BLOB_MAX_SECONDS=0), _BlobServer([]) as server:
        try:
            _fetch(server)
        except oci_registry.RegistryError as exc:
            assert "after 0 connections" in str(exc), exc
        else:
            raise AssertionError("the time limit was ignored")
    assert server.requests == []


def test_permanent_http_error_is_not_retried() -> None:
    with _patched(), _BlobServer([]) as server:
        client = oci_registry.RegistryClient(f"{server.origin}/owner/image@{BLOB_DIGEST}")
        missing = "sha256:" + "0" * 64
        try:
            client.fetch_blob(missing, 10)
        except oci_registry.RegistryError as exc:
            assert "HTTP 404" in str(exc), exc
        else:
            raise AssertionError("a missing blob was accepted")


def test_bearer_challenge_mid_download_keeps_received_bytes() -> None:
    # The first request and a later resume (an expired token) are both challenged. The
    # challenge arrives before any body byte, so the bytes already received are kept.
    plans = [{"challenge": True}, {"send": 10_000}, {"challenge": True}, {}]
    with _patched(), _BlobServer(plans) as server:
        assert _fetch(server) == BLOB
    assert [(r["range"], r["auth"]) for r in server.requests] == [
        (None, None),
        (None, "Bearer token-1"),
        ("bytes=10000-", "Bearer token-1"),
        ("bytes=10000-", "Bearer token-2"),
    ]


if __name__ == "__main__":
    test_inspect_runtime_schema_reads_exact_image_config_labels()
    test_inspect_runtime_schema_rejects_missing_labels_with_bootstrap_error()
    test_inspect_command_prints_the_labels_as_json()
    test_registry_reference_must_be_digest_qualified()
    test_registry_redirect_uses_destination_authority_without_credentials()
    test_truncated_blob_resumes_with_range_and_keeps_received_bytes()
    test_server_that_ignores_range_starts_over_from_its_full_body()
    test_corrupt_body_starts_over_with_a_fresh_hash()
    test_slow_connection_is_dropped_and_resumed_on_a_new_one()
    test_stalled_connection_times_out_and_resumes()
    test_attempt_and_time_limits_fail_with_a_clear_error()
    test_permanent_http_error_is_not_retried()
    test_bearer_challenge_mid_download_keeps_received_bytes()
    print("oci registry tests passed")
