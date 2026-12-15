#!/usr/bin/env python3
"""Reading a runtime image's build identity from its registry config label instead of pulling the image.

The label must give back the staged build_identity.json byte for byte, every manifest and the config must be
checked against the digest that names them, and an image without the label must say so with its own exit code so
the deploy helper can fall back to reading the file from the image.
"""

from __future__ import annotations

import base64
import contextlib
import hashlib
import importlib.util
import io
import json
import re
import sys
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
MODULE_PATH = ROOT / "scripts" / "ops" / "image-build-identity.py"
sys.path.insert(0, str(MODULE_PATH.parent))  # it imports oci_registry from beside itself, as it does when run
_spec = importlib.util.spec_from_file_location("image_build_identity", MODULE_PATH)
assert _spec and _spec.loader
reader = importlib.util.module_from_spec(_spec)
sys.modules[_spec.name] = reader
_spec.loader.exec_module(reader)

SOURCE_SHA = "0123456789abcdef0123456789abcdef01234567"
# The bytes generate_build_identity.py stages: indented JSON and a trailing newline.
IDENTITY = (
    json.dumps(
        {
            "built_at": "2026-12-05T22:00:00Z",
            "channel": "dev",
            "commit": SOURCE_SHA,
            "commit_short": SOURCE_SHA[:8],
            "dirty": False,
            "version": "0.1.88",
        },
        indent=2,
    )
    + "\n"
).encode()


def _digest(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


def _canonical(value: Any) -> bytes:
    return json.dumps(value, sort_keys=True, separators=(",", ":")).encode()


class FakeRegistry:
    """Serves whatever bytes it holds for a digest, as a lying or corrupted registry would."""

    def __init__(self) -> None:
        self.manifests: dict[str, bytes] = {}
        self.blobs: dict[str, bytes] = {}
        self.requests: list[str] = []

    def fetch_manifest(self, digest: str) -> tuple[bytes, str]:
        self.requests.append(f"manifest {digest}")
        return self.manifests[digest], "application/vnd.oci.image.manifest.v1+json"

    def fetch_blob(self, digest: str) -> io.BytesIO:
        self.requests.append(f"blob {digest}")
        return io.BytesIO(self.blobs[digest])


def _image(labels: dict[str, str]) -> tuple[FakeRegistry, str, dict[str, str]]:
    """A buildx-shaped image: an index naming a linux/amd64 manifest and an attestation manifest."""
    registry = FakeRegistry()
    config = _canonical({"architecture": "amd64", "os": "linux", "config": {"Labels": labels}})
    registry.blobs[_digest(config)] = config
    layer = b"a 456 MiB embedding model, never fetched"
    manifest = _canonical(
        {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.manifest.v1+json",
            "config": {"mediaType": "application/vnd.oci.image.config.v1+json", "digest": _digest(config), "size": len(config)},
            "layers": [{"mediaType": "application/vnd.oci.image.layer.v1.tar+gzip", "digest": _digest(layer), "size": len(layer)}],
        }
    )
    attestation = _canonical({"schemaVersion": 2, "config": {"digest": _digest(b"{}"), "size": 2}, "layers": []})
    registry.manifests[_digest(manifest)] = manifest
    registry.manifests[_digest(attestation)] = attestation
    index = _canonical(
        {
            "schemaVersion": 2,
            "mediaType": "application/vnd.oci.image.index.v1+json",
            "manifests": [
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": _digest(manifest), "size": len(manifest),
                 "platform": {"architecture": "amd64", "os": "linux"}},
                {"mediaType": "application/vnd.oci.image.manifest.v1+json", "digest": _digest(attestation), "size": len(attestation),
                 "platform": {"architecture": "unknown", "os": "unknown"}},
            ],
        }
    )
    registry.manifests[_digest(index)] = index
    names = {"index": _digest(index), "manifest": _digest(manifest), "config": _digest(config), "layer": _digest(layer)}
    return registry, _digest(index), names


LABELS = {
    "org.opencontainers.image.revision": SOURCE_SHA,
    reader.LABEL: base64.b64encode(IDENTITY).decode(),
}


def _run(registry: FakeRegistry, root: str) -> tuple[int, bytes, str]:
    stdout, stderr = io.BytesIO(), io.StringIO()
    wrapper = io.TextIOWrapper(stdout, encoding="utf-8")
    real_stdout = sys.stdout
    sys.stdout = wrapper
    try:
        with contextlib.redirect_stderr(stderr):
            code = reader.main(["--image", f"ghcr.io/cipher982/longhouse-runtime@{root}"], registry=registry)
        wrapper.flush()
    finally:
        sys.stdout = real_stdout
    return code, stdout.getvalue(), stderr.getvalue()


def test_label_gives_back_the_staged_file_from_three_small_requests() -> None:
    registry, root, names = _image(LABELS)
    code, out, err = _run(registry, root)
    assert code == 0, err
    assert out == IDENTITY, out
    assert registry.requests == [
        f"manifest {names['index']}",
        f"manifest {names['manifest']}",
        f"blob {names['config']}",
    ], registry.requests
    assert all(names["layer"] not in request for request in registry.requests)


def test_a_single_platform_manifest_root_needs_no_index() -> None:
    registry, _root, names = _image(LABELS)
    assert reader.read_build_identity(registry, names["manifest"]) == IDENTITY


def test_an_image_without_the_label_exits_3_for_the_fallback() -> None:
    registry, root, _names = _image({"org.opencontainers.image.revision": SOURCE_SHA})
    code, out, err = _run(registry, root)
    assert (code, out) == (reader.EXIT_NO_LABEL, b""), (code, out, err)
    assert reader.LABEL in err


def test_digest_mismatches_are_refused_at_every_level() -> None:
    for level in ("index", "manifest", "config"):
        registry, root, names = _image(LABELS)
        store = registry.blobs if level == "config" else registry.manifests
        # Valid JSON either way; only the digest tells them apart.
        tampered = store[names[level]] + b"\n"
        if level == "config":
            forged = IDENTITY.replace(SOURCE_SHA.encode(), b"f" * 40)
            tampered = _canonical(
                {"architecture": "amd64", "os": "linux", "config": {"Labels": {
                    **LABELS, reader.LABEL: base64.b64encode(forged).decode()}}}
            )
        store[names[level]] = tampered
        code, out, err = _run(registry, root)
        assert (code, out) == (1, b""), (level, code, out, err)
        assert "digest mismatch" in err, (level, err)


def test_a_malformed_label_is_refused_not_skipped() -> None:
    for value in ("not base64!", base64.b64encode(b"[1, 2]").decode(), base64.b64encode(b"{}").decode(), ""):
        registry, root, _names = _image({**LABELS, reader.LABEL: value})
        code, out, err = _run(registry, root)
        assert (code, out) == (1, b""), (value, code, err)


def test_an_index_without_a_unique_amd64_image_is_refused() -> None:
    registry, root, names = _image(LABELS)
    index = json.loads(registry.manifests[root])
    index["manifests"].append(dict(index["manifests"][0]))
    doubled = _canonical(index)
    registry.manifests[_digest(doubled)] = doubled
    code, _out, err = _run(registry, _digest(doubled))
    assert code == 1 and "linux/amd64" in err, err


def test_release_labels_the_image_and_every_deploy_checkout_carries_the_reader() -> None:
    release = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")
    assert "uses: ./.github/workflows/runtime-image.yml" in release
    release = (ROOT / ".github" / "workflows" / "runtime-image.yml").read_text(encoding="utf-8")
    assert "group: runtime-image-sha-" in release
    assert "cancel-in-progress: true" not in release
    assert "deploy-dogfood" not in release and "runtime-deploy.sh" not in release
    assert f"{reader.LABEL}=${{{{ steps.identity.outputs.label }}}}" in release
    assert re.search(r"base64 -w0 server/zerg/build_identity\.json", release)
    # Hosted Live QA runs the deploy helper from a sparse `.qa-tools` checkout; without the reader and the
    # registry client it imports there, it refuses.
    for workflow in ("release.yml", "provider-nightly.yml"):
        text = (ROOT / ".github" / "workflows" / workflow).read_text(encoding="utf-8")
        assert "path: .qa-tools" in text, workflow
        assert "scripts/ops/image-build-identity.py" in text, workflow
        assert "scripts/ops/oci_registry.py" in text, workflow
    helper = (ROOT / "scripts" / "lib" / "hosted-instance.sh").read_text(encoding="utf-8")
    assert "scripts/ops/image-build-identity.py" in helper
    assert "scripts/ops/oci_registry.py" in helper


if __name__ == "__main__":
    test_label_gives_back_the_staged_file_from_three_small_requests()
    test_a_single_platform_manifest_root_needs_no_index()
    test_an_image_without_the_label_exits_3_for_the_fallback()
    test_digest_mismatches_are_refused_at_every_level()
    test_a_malformed_label_is_refused_not_skipped()
    test_an_index_without_a_unique_amd64_image_is_refused()
    test_release_labels_the_image_and_every_deploy_checkout_carries_the_reader()
    print("image build identity tests passed")
