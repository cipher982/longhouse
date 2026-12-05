#!/usr/bin/env python3
"""Read a runtime image's build identity from its registry config, without pulling the image.

The Release build records the staged server/zerg/build_identity.json, base64-encoded, as the image
label `ai.longhouse.build-identity.base64`. This reads it with three small registry requests: the
manifest (or index) the image digest names, its linux/amd64 child manifest, and the config blob that
manifest names. Each is checked against the digest that addresses it, the same chain of trust as
reading the file out of the image's layers, for a few KB instead of the whole image.

Usage: image-build-identity.py --image REGISTRY/REPOSITORY@sha256:DIGEST

Exit 0 prints the identity file's exact bytes. Exit 3 means the image has no such label (built
before it existed); the caller may read the file from the image itself. Exit 1 is any other failure,
including a digest mismatch or a malformed label, and the caller must refuse.

Credentials: REGISTRY_TOKEN (a bearer token), or REGISTRY_USERNAME and REGISTRY_PASSWORD, as for
`release-artifacts.py inspect`, whose RegistryClient this uses unchanged.
"""

from __future__ import annotations

import argparse
import base64
import binascii
import hashlib
import importlib.util
import json
import os
import re
import socket
import sys
import time
from pathlib import Path
from types import ModuleType
from typing import Any, Mapping, Protocol

LABEL = "ai.longhouse.build-identity.base64"
EXIT_NO_LABEL = 3
SHA256_RE = re.compile(r"sha256:[0-9a-f]{64}")
# An index may point at another index; real images are one or two levels deep.
MAX_MANIFEST_DEPTH = 4


class Registry(Protocol):
    def fetch_manifest(self, digest: str) -> tuple[bytes, str]: ...

    def fetch_blob(self, digest: str) -> Any: ...


class IdentityError(RuntimeError):
    """The image's identity could not be read or did not verify: refuse."""


class IdentityLabelMissing(IdentityError):
    """The image predates the label: the caller may read the file from the image instead."""


def _release_artifacts() -> ModuleType:
    """The registry client of release-artifacts.py, loaded as-is (its file name is not importable)."""
    name = "release_artifacts"
    if name in sys.modules:
        return sys.modules[name]
    path = Path(__file__).resolve().with_name("release-artifacts.py")
    spec = importlib.util.spec_from_file_location(name, path)
    if spec is None or spec.loader is None:
        raise IdentityError(f"cannot load {path}")
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module  # its dataclasses resolve their annotations through sys.modules
    spec.loader.exec_module(module)
    return module


def _verified(payload: Any, digest: str, size: int | None, what: str) -> bytes:
    data = payload
    if hasattr(payload, "read"):
        try:
            data = payload.read()
        finally:
            payload.close()
    if not isinstance(data, bytes):
        raise IdentityError(f"{what} {digest} did not arrive as bytes")
    if "sha256:" + hashlib.sha256(data).hexdigest() != digest:
        raise IdentityError(f"{what} digest mismatch: the registry returned other bytes for {digest}")
    if size is not None and len(data) != size:
        raise IdentityError(f"{what} {digest} is {len(data)} bytes, its descriptor says {size}")
    return data


def _json_object(data: bytes, what: str) -> dict[str, Any]:
    try:
        value = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise IdentityError(f"{what} is not valid JSON") from exc
    if not isinstance(value, dict):
        raise IdentityError(f"{what} must be a JSON object")
    return value


def _descriptor(value: Any, what: str) -> tuple[str, int]:
    if not isinstance(value, Mapping):
        raise IdentityError(f"{what} descriptor is not an object")
    digest, size = value.get("digest"), value.get("size")
    if not isinstance(digest, str) or not SHA256_RE.fullmatch(digest):
        raise IdentityError(f"{what} descriptor has no sha256 digest")
    if not isinstance(size, int) or size < 0:
        raise IdentityError(f"{what} descriptor has no size")
    return digest, size


def _amd64_child(index: Mapping[str, Any]) -> tuple[str, int]:
    """The linux/amd64 manifest of an index, chosen exactly as release-artifacts.py inspect chooses it."""
    values = index.get("manifests")
    if not isinstance(values, list) or not values:
        raise IdentityError("image index lists no manifests")
    candidates = [
        value
        for value in values
        if isinstance(value, Mapping)
        and isinstance(value.get("platform"), Mapping)
        and value["platform"].get("os") == "linux"
        and value["platform"].get("architecture") == "amd64"
    ]
    if not candidates and len(values) == 1:
        candidates = values
    if len(candidates) != 1:
        raise IdentityError("image index has no unique linux/amd64 manifest")
    return _descriptor(candidates[0], "platform manifest")


def image_config(registry: Registry, image_digest: str) -> bytes:
    """The verified config blob of the linux/amd64 image that `image_digest` names."""
    digest, size = image_digest.strip().lower(), None
    if not SHA256_RE.fullmatch(digest):
        raise IdentityError(f"expected a sha256 image digest, got {image_digest!r}")
    for _ in range(MAX_MANIFEST_DEPTH):
        data, _media_type = registry.fetch_manifest(digest)
        manifest = _json_object(_verified(data, digest, size, "manifest"), f"manifest {digest}")
        if "config" in manifest:
            config_digest, config_size = _descriptor(manifest["config"], "config")
            return _verified(registry.fetch_blob(config_digest), config_digest, config_size, "config")
        digest, size = _amd64_child(manifest)
    raise IdentityError(f"no image config within {MAX_MANIFEST_DEPTH} manifest levels of {image_digest}")


def build_identity_from_config(config_data: bytes) -> bytes:
    """The identity file bytes the label holds; IdentityLabelMissing when the image has no label."""
    config = _json_object(config_data, "image config")
    section = config.get("config")
    labels = section.get("Labels") if isinstance(section, Mapping) else None
    value = labels.get(LABEL) if isinstance(labels, Mapping) else None
    if value is None:
        raise IdentityLabelMissing(f"the image has no {LABEL} label")
    if not isinstance(value, str) or not value:
        raise IdentityError(f"the {LABEL} label is empty")
    try:
        identity = base64.b64decode(value, validate=True)
    except (binascii.Error, ValueError) as exc:
        raise IdentityError(f"the {LABEL} label is not base64") from exc
    parsed = _json_object(identity, f"the {LABEL} label")
    if not parsed:
        raise IdentityError(f"the {LABEL} label holds an empty identity")
    return identity


def read_build_identity(registry: Registry, image_digest: str) -> bytes:
    return build_identity_from_config(image_config(registry, image_digest))


def main(argv: list[str] | None = None, registry: Registry | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    parser.add_argument("--image", required=True, help="digest-qualified image reference (repository@sha256:...)")
    args = parser.parse_args(argv)
    # RegistryClient opens connections without a timeout; bound every connect and read.
    socket.setdefaulttimeout(float(os.environ.get("LH_IMAGE_IDENTITY_SOCKET_TIMEOUT_SECONDS", "30")))
    started = time.monotonic()
    failures: tuple[type[BaseException], ...] = (IdentityError, OSError)
    try:
        if registry is None:
            artifacts = _release_artifacts()
            failures = (*failures, artifacts.ArtifactError)
            client = artifacts.RegistryClient(
                args.image,
                username=os.environ.get("REGISTRY_USERNAME") or None,
                password=os.environ.get("REGISTRY_PASSWORD") or None,
                token=os.environ.get("REGISTRY_TOKEN") or None,
            )
            registry, image_digest = client, client.image_digest
        else:
            image_digest = args.image.rsplit("@", 1)[-1]
        identity = read_build_identity(registry, image_digest)
    except IdentityLabelMissing as exc:
        print(f"image-build-identity: {exc}", file=sys.stderr)
        return EXIT_NO_LABEL
    except failures as exc:
        print(f"image-build-identity: ERROR: {exc}", file=sys.stderr)
        return 1
    print(
        f"image-build-identity: read {LABEL} from the registry config in {time.monotonic() - started:.1f}s",
        file=sys.stderr,
    )
    sys.stdout.buffer.write(identity)
    sys.stdout.flush()
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
