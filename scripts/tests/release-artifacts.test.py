#!/usr/bin/env python3
"""Focused regressions for immutable OCI archive publication and restore."""

from __future__ import annotations

import hashlib
import http.server
import importlib.util
import json
import sys
import tempfile
import threading
import time
from pathlib import Path
from typing import Any
from urllib.request import Request


MODULE_PATH = Path(__file__).resolve().parents[1] / "ops" / "release-artifacts.py"
_spec = importlib.util.spec_from_file_location("release_artifacts", MODULE_PATH)
assert _spec and _spec.loader
release_artifacts = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = release_artifacts
_spec.loader.exec_module(release_artifacts)


SOURCE_SHA = "0123456789abcdef0123456789abcdef01234567"


def _digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def _descriptor(data: bytes, media_type: str) -> dict[str, Any]:
    return {"mediaType": media_type, "digest": _digest(data), "size": len(data)}


class MemoryStore:
    def __init__(self) -> None:
        self.objects: dict[str, bytes] = {}
        self.fail_key: str | None = None

    def put_immutable(self, key: str, data: Any, *, content_type: str) -> bool:
        del content_type
        if hasattr(data, "read"):
            data.seek(0)
            data = data.read()
        if key == self.fail_key:
            raise release_artifacts.ArtifactError("simulated interrupted publication")
        previous = self.objects.get(key)
        if previous is not None:
            if previous != data:
                raise release_artifacts.ArtifactConflict(key)
            return False
        self.objects[key] = data
        return True

    def get(self, key: str) -> bytes:
        try:
            return self.objects[key]
        except KeyError as exc:
            raise release_artifacts.ArtifactError(f"missing {key}") from exc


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


def _fixture() -> tuple[FakeRegistry, str, dict[str, Any]]:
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
    identity = {"version": "0.1.0", "commit": SOURCE_SHA, "dirty": False, "channel": "main"}
    return registry, root, identity


def test_publish_and_fetch_complete_closure_without_registry() -> None:
    registry, root, identity = _fixture()
    store = MemoryStore()
    receipt = release_artifacts.publish_archive(
        registry=registry,
        store=store,
        image_digest=root,
        source_sha=SOURCE_SHA,
        build_run_id="1001",
        build_attempt=2,
        build_identity=identity,
        registry_image=f"ghcr.io/cipher982/longhouse-runtime@{root}",
    )
    assert receipt["sealed"] is True
    assert receipt["blob_count"] == 3
    fetch_count = registry.fetches
    with tempfile.TemporaryDirectory() as directory:
        restored = release_artifacts.fetch_archive(store=store, image_digest=root, output=Path(directory) / "layout")
        assert restored["layout_verified"] is True
        layout = json.loads((Path(directory) / "layout" / "index.json").read_text())
        assert layout["manifests"][0]["digest"] == root
        assert registry.fetches == fetch_count

def test_receipt_reads_back_a_sealed_archive_and_refuses_a_missing_one() -> None:
    registry, root, identity = _fixture()
    store = MemoryStore()
    try:
        release_artifacts.sealed_receipt(store=store, image_digest=root)
        raise AssertionError("an absent archive must not produce a receipt")
    except release_artifacts.ArtifactError:
        pass
    published = release_artifacts.publish_archive(
        registry=registry, store=store, image_digest=root, source_sha=SOURCE_SHA,
        build_run_id="1001", build_attempt=1, build_identity=identity,
    )
    receipt = release_artifacts.sealed_receipt(store=store, image_digest=root)
    assert receipt["sealed"] is True and receipt["image_digest"] == root and receipt["source_sha"] == SOURCE_SHA
    assert receipt["blob_count"] == published["blob_count"] and receipt["manifest_key"] == published["manifest_key"]
    other = "sha256:" + "f" * 64
    store.objects[release_artifacts.manifest_key(other)] = store.objects[release_artifacts.manifest_key(root)]
    try:
        release_artifacts.sealed_receipt(store=store, image_digest=other)
        raise AssertionError("a manifest of another digest must not pass")
    except release_artifacts.ArtifactError:
        pass


def test_inspect_runtime_schema_reads_exact_image_config_labels() -> None:
    registry, root, _identity = _fixture()
    assert release_artifacts.inspect_runtime_schema(registry=registry, image_digest=root) == {
        "image_digest": root,
        "source_sha": SOURCE_SHA,
        "schema_version": 5,
        "schema_min_reader": 5,
        "schema_max_reader": 5,
    }


def test_inspect_runtime_schema_rejects_missing_labels_with_bootstrap_error() -> None:
    registry, root, _identity = _fixture()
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
        release_artifacts.inspect_runtime_schema(
            registry=missing_registry, image_digest=missing_root
        )
    except release_artifacts.ArtifactError as exc:
        assert "bootstrap" in str(exc)
    else:
        raise AssertionError("image without schema labels was accepted")


def test_fetch_accepts_oci_index_root_without_layers_field() -> None:
    config = b'{"architecture":"amd64","os":"linux","rootfs":{"type":"layers","diff_ids":[]}}'
    layer = b"index-root layer bytes"
    config_ref = _descriptor(config, "application/vnd.oci.image.config.v1+json")
    layer_ref = _descriptor(layer, "application/vnd.oci.image.layer.v1.tar+gzip")
    child_value = {
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.manifest.v1+json",
        "config": config_ref,
        "layers": [layer_ref],
    }
    child = json.dumps(child_value, sort_keys=True, separators=(",", ":")).encode()
    child_ref = _descriptor(child, child_value["mediaType"])
    root_value = {
        "schemaVersion": 2,
        "mediaType": "application/vnd.oci.image.index.v1+json",
        "manifests": [child_ref],
    }
    root = json.dumps(root_value, sort_keys=True, separators=(",", ":")).encode()
    root_digest = _digest(root)
    registry = FakeRegistry(
        manifests={
            root_digest: (root, root_value["mediaType"]),
            child_ref["digest"]: (child, child_value["mediaType"]),
        },
        blobs={config_ref["digest"]: config, layer_ref["digest"]: layer},
    )
    store = MemoryStore()
    release_artifacts.publish_archive(
        registry=registry,
        store=store,
        image_digest=root_digest,
        source_sha=SOURCE_SHA,
        build_run_id="1002",
        build_attempt=1,
        build_identity={"version": "0.1.0", "commit": SOURCE_SHA},
    )
    with tempfile.TemporaryDirectory() as directory:
        restored = release_artifacts.fetch_archive(
            store=store,
            image_digest=root_digest,
            output=Path(directory) / "layout",
        )
        assert restored["layout_verified"] is True


def test_fetch_rejects_corrupt_or_missing_referenced_blob() -> None:
    registry, root, identity = _fixture()
    store = MemoryStore()
    release_artifacts.publish_archive(
        registry=registry,
        store=store,
        image_digest=root,
        source_sha=SOURCE_SHA,
        build_run_id="1001",
        build_attempt=1,
        build_identity=identity,
    )
    manifest = json.loads(store.objects[release_artifacts.manifest_key(root)])
    layer = next(item for item in manifest["blobs"] if item["kind"] == "layer")
    store.objects[layer["key"]] = b"corrupt"
    with tempfile.TemporaryDirectory() as directory:
        try:
            release_artifacts.fetch_archive(store=store, image_digest=root, output=Path(directory) / "corrupt")
        except release_artifacts.ArtifactError as exc:
            assert "verification failed" in str(exc)
        else:
            raise AssertionError("corrupt blob was accepted")
    del store.objects[layer["key"]]
    with tempfile.TemporaryDirectory() as directory:
        try:
            release_artifacts.fetch_archive(store=store, image_digest=root, output=Path(directory) / "missing")
        except release_artifacts.ArtifactError as exc:
            assert "missing" in str(exc)
        else:
            raise AssertionError("missing referenced blob was accepted")


def test_interrupted_publication_leaves_reusable_blobs_but_no_sealed_receipt() -> None:
    registry, root, identity = _fixture()
    store = MemoryStore()
    store.fail_key = release_artifacts.manifest_key(root)
    try:
        release_artifacts.publish_archive(
            registry=registry,
            store=store,
            image_digest=root,
            source_sha=SOURCE_SHA,
            build_run_id="1001",
            build_attempt=1,
            build_identity=identity,
        )
    except release_artifacts.ArtifactError:
        pass
    else:
        raise AssertionError("interrupted publication unexpectedly sealed")
    assert release_artifacts.manifest_key(root) not in store.objects
    assert len(store.objects) == 3
    store.fail_key = None
    receipt = release_artifacts.publish_archive(
        registry=registry,
        store=store,
        image_digest=root,
        source_sha=SOURCE_SHA,
        build_run_id="1001",
        build_attempt=1,
        build_identity=identity,
    )
    assert receipt["blobs_written"] == 0
    assert receipt["sealed"] is True


def test_digest_qualification_and_immutable_conflict() -> None:
    registry, root, identity = _fixture()
    store = MemoryStore()
    try:
        release_artifacts.RegistryClient("ghcr.io/cipher982/longhouse-runtime:latest")
    except release_artifacts.ArtifactError:
        pass
    else:
        raise AssertionError("tag-only registry reference was accepted")
    release_artifacts.publish_archive(
        registry=registry,
        store=store,
        image_digest=root,
        source_sha=SOURCE_SHA,
        build_run_id="1001",
        build_attempt=1,
        build_identity=identity,
    )
    other_identity = dict(identity, version="0.1.1")
    try:
        release_artifacts.publish_archive(
            registry=registry,
            store=store,
            image_digest=root,
            source_sha=SOURCE_SHA,
            build_run_id="1001",
            build_attempt=1,
            build_identity=other_identity,
        )
    except release_artifacts.ArtifactConflict:
        pass
    else:
        raise AssertionError("conflicting sealed metadata was accepted")


def test_registry_redirect_uses_destination_authority_without_credentials() -> None:
    request = Request(
        "https://ghcr.io/v2/owner/image/blobs/sha256:example",
        headers={"Authorization": "Bearer intentionally-not-a-credential", "Range": "bytes=1024-"},
    )
    request.add_unredirected_header("Host", "ghcr.io")
    redirected = release_artifacts._SafeRedirectHandler(("https", "ghcr.io")).redirect_request(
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
        return release_artifacts.RegistryClient(f"{self.origin}/owner/image@{BLOB_DIGEST}")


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
        self.saved = {name: getattr(release_artifacts, name) for name in [*self.values, "_log"]}
        for name, value in self.values.items():
            setattr(release_artifacts, name, value)
        release_artifacts._log = self.notes.append
        return self

    def __exit__(self, *exc: Any) -> None:
        for name, value in self.saved.items():
            setattr(release_artifacts, name, value)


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
        except release_artifacts.ArtifactError as exc:
            assert "after 3 connections" in str(exc) and "did not match the digest" in str(exc), exc
        else:
            raise AssertionError("a blob that never verifies was accepted")
    assert len(server.requests) == 3
    with _patched(_BLOB_MAX_SECONDS=0), _BlobServer([]) as server:
        try:
            _fetch(server)
        except release_artifacts.ArtifactError as exc:
            assert "after 0 connections" in str(exc), exc
        else:
            raise AssertionError("the time limit was ignored")
    assert server.requests == []


def test_permanent_http_error_is_not_retried() -> None:
    with _patched(), _BlobServer([]) as server:
        client = release_artifacts.RegistryClient(f"{server.origin}/owner/image@{BLOB_DIGEST}")
        missing = "sha256:" + "0" * 64
        try:
            client.fetch_blob(missing, 10)
        except release_artifacts.ArtifactError as exc:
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


class _FlakyS3:
    """A boto3-shaped client whose first calls fail with the given error code, then behave."""

    def __init__(self, code: str, failures: int) -> None:
        self.code, self.failures, self.calls, self.objects = code, failures, 0, {}

    def _maybe_fail(self) -> None:
        self.calls += 1
        if self.calls <= self.failures:
            exc = Exception(self.code)
            exc.response = {"Error": {"Code": self.code}}  # type: ignore[attr-defined]
            raise exc

    def head_object(self, Bucket: str, Key: str) -> dict[str, Any]:
        self._maybe_fail()
        if Key not in self.objects:
            exc = Exception("404")
            exc.response = {"Error": {"Code": "404"}}  # type: ignore[attr-defined]
            raise exc
        body, meta = self.objects[Key]
        return {"ContentLength": len(body), "Metadata": meta}

    def put_object(self, **kw: Any) -> None:
        self.objects[kw["Key"]] = (kw["Body"], kw["Metadata"])


def test_transient_object_store_errors_are_retried_with_backoff_and_others_are_not() -> None:
    slept: list[float] = []
    real_sleep, release_artifacts._sleep = release_artifacts._sleep, slept.append
    try:
        client = _FlakyS3("503", failures=3)
        store = release_artifacts.S3ArchiveStore(client, bucket="b", prefix="p")
        assert store.put_immutable("k", b"data", content_type="x") is True
        assert slept == [1.0, 2.0, 4.0]
        # a store that stays down fails with the original message once the receipt store's own budget is spent
        slept.clear()
        store = release_artifacts.S3ArchiveStore(_FlakyS3("503", failures=99), bucket="b")
        try:
            store.put_immutable("k", b"data", content_type="x")
        except release_artifacts.ArtifactError as exc:
            assert "archive object head failed: 503" in str(exc)
        else:
            raise AssertionError("expected a failure")
        assert sum(slept) == release_artifacts._RETRY_SECONDS and max(slept) == release_artifacts._RETRY_DELAY_MAX_S
        # the same store, the same budget: the longest recorded MinIO stall (114 s) fits inside it
        sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ops"))
        import ci_receipts

        assert release_artifacts._RETRY_SECONDS == ci_receipts.RETRY_SECONDS
        # an authorization error is final at once
        slept.clear()
        flaky = _FlakyS3("AccessDenied", failures=99)
        try:
            release_artifacts.S3ArchiveStore(flaky, bucket="b").put_immutable("k", b"d", content_type="x")
        except release_artifacts.ArtifactError:
            pass
        assert slept == [] and flaky.calls == 1
    finally:
        release_artifacts._sleep = real_sleep


if __name__ == "__main__":
    test_publish_and_fetch_complete_closure_without_registry()
    test_receipt_reads_back_a_sealed_archive_and_refuses_a_missing_one()
    test_inspect_runtime_schema_reads_exact_image_config_labels()
    test_inspect_runtime_schema_rejects_missing_labels_with_bootstrap_error()
    test_fetch_accepts_oci_index_root_without_layers_field()
    test_fetch_rejects_corrupt_or_missing_referenced_blob()
    test_interrupted_publication_leaves_reusable_blobs_but_no_sealed_receipt()
    test_digest_qualification_and_immutable_conflict()
    test_registry_redirect_uses_destination_authority_without_credentials()
    test_transient_object_store_errors_are_retried_with_backoff_and_others_are_not()
    test_truncated_blob_resumes_with_range_and_keeps_received_bytes()
    test_server_that_ignores_range_starts_over_from_its_full_body()
    test_corrupt_body_starts_over_with_a_fresh_hash()
    test_slow_connection_is_dropped_and_resumed_on_a_new_one()
    test_stalled_connection_times_out_and_resumes()
    test_attempt_and_time_limits_fail_with_a_clear_error()
    test_permanent_http_error_is_not_retried()
    test_bearer_challenge_mid_download_keeps_received_bytes()
    print("release artifact tests passed")
