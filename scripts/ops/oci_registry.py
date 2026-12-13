#!/usr/bin/env python3
"""Read exact runtime images from an OCI registry, by digest, without pulling them.

RegistryClient fetches manifests and blobs from a registry's v2 API, verifies every
byte against the digest that names it, answers bearer challenges, and downloads a
blob over as many connections as it takes. Standard library only: the deploy
helpers run it under a bare `python3` on runners and laptops.

Command:
  inspect --image REGISTRY/REPOSITORY@sha256:DIGEST
      Print the source revision and catalog-schema labels of that exact image
      as JSON: image_digest, source_sha, schema_version, schema_min_reader,
      schema_max_reader. Exit 1 when the labels are missing or malformed.

Credentials: --registry-token or REGISTRY_TOKEN (a bearer token), or
--registry-username/--registry-password, falling back to REGISTRY_USERNAME or
GITHUB_ACTOR and REGISTRY_PASSWORD or GITHUB_TOKEN.
"""

from __future__ import annotations

import argparse
import base64
import hashlib
import http.client
import json
import os
import re
import sys
import tempfile
import time
import urllib.error
import urllib.parse
import urllib.request
from typing import Any, BinaryIO, Mapping, Protocol


_SHA256_RE = re.compile(r"^sha256:[0-9a-f]{64}$")
_GIT_SHA_RE = re.compile(r"^[0-9a-f]{40}$")


class RegistryError(RuntimeError):
    """An image cannot be safely read from the registry."""


def normalize_digest(value: str) -> str:
    digest = value.strip().lower()
    if not _SHA256_RE.fullmatch(digest):
        raise RegistryError(f"expected a sha256 image/blob digest, got {value!r}")
    return digest


def digest_bytes(data: bytes) -> str:
    return "sha256:" + hashlib.sha256(data).hexdigest()


class Registry(Protocol):
    def fetch_manifest(self, digest: str) -> tuple[bytes, str]: ...

    def fetch_blob(self, digest: str, size: int | None = None) -> bytes | BinaryIO: ...


def _parse_image_reference(value: str) -> tuple[str, str, str]:
    if "@" not in value:
        raise RegistryError("registry image reference must be digest-qualified (image@sha256:...)")
    repository_ref, digest_value = value.rsplit("@", 1)
    digest = normalize_digest(digest_value)
    parsed = urllib.parse.urlsplit(repository_ref if "://" in repository_ref else "https://" + repository_ref)
    registry = parsed.netloc
    repository = parsed.path.strip("/")
    if not registry or not repository or "/" not in repository:
        raise RegistryError(f"invalid registry image reference: {value!r}")
    return registry, repository, digest


# Every registry request times out a stalled connect or socket read.
_HTTP_TIMEOUT_S = 30.0

# A blob body comes from the registry's CDN after a redirect. On a congested route most connections to
# that CDN crawl while an occasional new one is fast, and a connection cut mid-body used to surface only
# as a digest mismatch once the whole blob was read. So a blob downloads over as many connections as it
# needs: a connection that stays under _BLOB_SLOW_MIN_BYTES for a whole _BLOB_SLOW_WINDOW_S (about
# 1 MiB/s) is dropped while more than _BLOB_SLOW_MIN_REMAINING is left, and each new connection resumes
# with a Range request through a fresh redirect, so it gets a new signed URL and often a new path.
# Bytes already received survive a resume; only a server that ignores Range or a corrupt body starts
# the blob over. A blob gives up after _BLOB_MAX_CONNECTIONS connections or _BLOB_MAX_SECONDS.
_BLOB_SLOW_WINDOW_S = 20.0
_BLOB_SLOW_MIN_BYTES = 20 * 1024 * 1024
_BLOB_SLOW_MIN_REMAINING = 8 * 1024 * 1024
_BLOB_MAX_CONNECTIONS = 60
_BLOB_MAX_SECONDS = 30 * 60.0
_BLOB_RETRY_DELAY_MAX_S = 10.0  # backoff cap after a connection that delivered nothing
_BLOB_READ_CHUNK = 1024 * 1024
_TRANSIENT_HTTP_STATUSES = frozenset({408, 425, 429, 500, 502, 503, 504})
_CONTENT_RANGE_RE = re.compile(r"^bytes (\d+)-(\d+)/(\d+|\*)$")
_monotonic = time.monotonic
_sleep = time.sleep


def _log(message: str) -> None:
    # stdout carries the command's JSON; progress notes go to stderr.
    print(f"oci-registry: {message}", file=sys.stderr, flush=True)


def _header_int(value: str | None) -> int | None:
    value = (value or "").strip()
    return int(value) if value.isdigit() else None


def _content_range(value: str | None) -> tuple[int, int | None] | None:
    """(first byte, total size or None) from a `bytes first-last/total` Content-Range."""
    match = _CONTENT_RANGE_RE.fullmatch((value or "").strip())
    if match is None:
        return None
    total = match.group(3)
    return int(match.group(1)), None if total == "*" else int(total)


class _SafeRedirectHandler(urllib.request.HTTPRedirectHandler):
    def __init__(self, registry_origin: tuple[str, str]) -> None:
        super().__init__()
        self.registry_origin = registry_origin

    def redirect_request(self, request: Any, fp: Any, code: int, msg: str, headers: Any, newurl: str) -> Any:
        target = urllib.parse.urlsplit(newurl)
        if target.scheme != "https" or target.username or target.password:
            raise RegistryError("registry redirects must remain HTTPS without URL credentials")
        target_origin = (target.scheme.lower(), target.netloc.lower())
        redirected_headers = dict(request.headers)
        redirected_headers.pop("Host", None)
        if target_origin != self.registry_origin:
            redirected_headers.pop("Authorization", None)
        return urllib.request.Request(
            newurl,
            data=request.data,
            headers=redirected_headers,
            origin_req_host=request.origin_req_host,
            unverifiable=True,
            method=request.get_method(),
        )


class RegistryClient:
    """One digest-qualified image reference (`registry/owner/name@sha256:...`) and its registry."""

    def __init__(self, image: str, *, username: str | None = None, password: str | None = None, token: str | None = None) -> None:
        self.registry, self.repository, self.image_digest = _parse_image_reference(image)
        self.scheme = "https"
        parsed = urllib.parse.urlsplit(image if "://" in image else "https://" + image)
        if parsed.scheme in {"http", "https"}:
            self.scheme = parsed.scheme
        self.username = username
        self.password = password
        self.token = token
        if self.scheme != "https" and (self.username or self.password or self.token):
            raise RegistryError("refusing registry credentials over plaintext HTTP")
        self._bearer: str | None = token
        self._opener = urllib.request.build_opener(
            _SafeRedirectHandler(("https", self.registry.lower()))
        )

    def _url(self, suffix: str) -> str:
        return f"{self.scheme}://{self.registry}/v2/{self.repository}/{suffix}"

    def _open(self, suffix: str, headers: Mapping[str, str] | None = None) -> Any:
        """Open one registry request and return the response before any body is read.

        A 401 bearer challenge is answered once and the request repeated, so the
        caller never sees a challenge and never has body bytes to undo. Other HTTP
        and network errors propagate for the caller to classify.
        """

        def attempt() -> Any:
            request_headers = dict(headers or {})
            if self._bearer:
                request_headers["Authorization"] = f"Bearer {self._bearer}"
            request = urllib.request.Request(self._url(suffix), headers=request_headers)
            return self._opener.open(request, timeout=_HTTP_TIMEOUT_S)

        try:
            return attempt()
        except urllib.error.HTTPError as exc:
            if exc.code != 401:
                raise
            challenge = exc.headers.get("WWW-Authenticate", "")
            exc.close()
        self._authenticate(challenge)
        return attempt()

    def _request(self, suffix: str, *, accept: str | None = None) -> tuple[bytes, Mapping[str, str]]:
        try:
            with self._open(suffix, {"Accept": accept} if accept else None) as response:
                return response.read(), response.headers
        except urllib.error.HTTPError as exc:
            raise RegistryError(f"registry request failed: HTTP {exc.code}") from exc
        except (OSError, http.client.HTTPException) as exc:
            raise RegistryError(f"registry request failed: {getattr(exc, 'reason', exc)}") from exc

    def _authenticate(self, challenge: str) -> None:
        if not challenge.lower().startswith("bearer "):
            raise RegistryError("registry requires unsupported authentication")
        params = dict(re.findall(r'(\w+)="([^"]*)"', challenge[7:]))
        realm = params.get("realm")
        if not realm:
            raise RegistryError("registry bearer challenge has no realm")
        realm_parts = urllib.parse.urlsplit(realm)
        if realm_parts.scheme != self.scheme or realm_parts.netloc != self.registry:
            raise RegistryError("registry auth realm must match the registry origin")
        query = {
            "service": params.get("service", self.registry),
            "scope": params.get("scope", f"repository:{self.repository}:pull"),
        }
        token_url = realm + ("&" if "?" in realm else "?") + urllib.parse.urlencode(query)
        request = urllib.request.Request(token_url)
        if self.username and self.password:
            raw = f"{self.username}:{self.password}".encode("utf-8")
            request.add_header("Authorization", "Basic " + base64.b64encode(raw).decode("ascii"))
        try:
            with self._opener.open(request, timeout=_HTTP_TIMEOUT_S) as response:
                payload = json.loads(response.read().decode("utf-8"))
        except (OSError, http.client.HTTPException, json.JSONDecodeError) as exc:
            raise RegistryError("registry bearer token request failed") from exc
        token = payload.get("token") or payload.get("access_token")
        if not isinstance(token, str) or not token:
            raise RegistryError("registry bearer token response had no token")
        self._bearer = token

    def fetch_manifest(self, digest: str) -> tuple[bytes, str]:
        digest = normalize_digest(digest)
        data, headers = self._request(
            f"manifests/{digest}",
            accept=", ".join(
                (
                    "application/vnd.oci.image.index.v1+json",
                    "application/vnd.oci.image.manifest.v1+json",
                    "application/vnd.docker.distribution.manifest.list.v2+json",
                    "application/vnd.docker.distribution.manifest.v2+json",
                )
            ),
        )
        if digest_bytes(data) != digest:
            raise RegistryError(f"registry manifest digest mismatch for {digest}")
        media_type = headers.get("Content-Type", "application/vnd.oci.image.manifest.v1+json").split(";", 1)[0]
        return data, media_type

    def fetch_blob(self, digest: str, size: int | None = None) -> BinaryIO:
        """Download one blob over as many connections as it takes; the result hashes to `digest`.

        `size` is the descriptor size when the caller has it. Without it the server's
        Content-Length or Content-Range total stands in, so a short body is resumed
        rather than mistaken for a corrupt one.
        """
        digest = normalize_digest(digest)
        payload = tempfile.SpooledTemporaryFile(max_size=1024 * 1024, mode="w+b")
        blob = _BlobDownload(payload, size)
        started = _monotonic()
        deadline = started + _BLOB_MAX_SECONDS
        problem = "the time limit passed before the first connection"
        connections = 0
        idle = 0  # consecutive connections that delivered no bytes
        try:
            while connections < _BLOB_MAX_CONNECTIONS and _monotonic() < deadline:
                if connections:
                    _log(f"blob {digest[:19]}: {problem}; connection {connections + 1} continues from {blob.progress()}")
                connections += 1
                problem, got = self._blob_connection(digest, blob, deadline)
                if problem is None:
                    if connections > 1:
                        _log(f"blob {digest[:19]}: complete after {connections} connections in {_monotonic() - started:.0f}s")
                    payload.seek(0)
                    return payload
                idle = 0 if got else idle + 1
                if idle:
                    delay = min(_BLOB_RETRY_DELAY_MAX_S, 2.0 ** (idle - 1))
                    if _monotonic() + delay >= deadline:
                        break
                    _sleep(delay)
        except BaseException:
            payload.close()
            raise
        payload.close()
        raise RegistryError(
            f"registry blob {digest} did not download after {connections} connections in "
            f"{_monotonic() - started:.0f}s (reached {blob.progress()}; last problem: {problem})"
        )

    def _blob_connection(self, digest: str, blob: _BlobDownload, deadline: float) -> tuple[str | None, int]:
        """One connection of a blob download: (None, bytes read) once the blob verifies, else (problem, bytes read)."""
        offset = blob.received
        try:
            response = self._open(f"blobs/{digest}", {"Range": f"bytes={offset}-"} if offset else None)
        except urllib.error.HTTPError as exc:
            exc.close()
            if exc.code == 416 and offset:
                blob.start_over()
                return "the server refused the resume range", 0
            if exc.code in _TRANSIENT_HTTP_STATUSES:
                return f"HTTP {exc.code}", 0
            raise RegistryError(f"registry blob request failed for {digest}: HTTP {exc.code}") from exc
        except (OSError, http.client.HTTPException) as exc:
            return f"connection failed: {getattr(exc, 'reason', exc)}", 0

        got = 0
        with response:
            status = response.status
            if status == 206 and offset:
                content_range = _content_range(response.headers.get("Content-Range"))
                if content_range is None or content_range[0] != offset:
                    blob.start_over()
                    return "the server answered the resume with a different range", 0
                announced = content_range[1]
            elif status == 200:
                if offset:
                    _log(f"blob {digest[:19]}: the server ignored the resume range; starting over from byte 0")
                    blob.start_over()
                announced = _header_int(response.headers.get("Content-Length"))
            else:
                return f"unexpected HTTP {status}", 0
            if announced is not None:
                if blob.total is None:
                    blob.total = announced
                elif announced != blob.total:
                    blob.start_over()
                    return f"the server announced {announced} bytes for a {blob.total}-byte blob", 0

            # read1 makes at most one socket read, so the rate check below runs as bytes arrive.
            read = getattr(response, "read1", None) or response.read
            window_start, window_bytes = _monotonic(), 0
            try:
                while True:
                    chunk = read(_BLOB_READ_CHUNK)
                    if not chunk:
                        break
                    blob.append(chunk)
                    got += len(chunk)
                    window_bytes += len(chunk)
                    if blob.total is not None and blob.received >= blob.total:
                        break
                    now = _monotonic()
                    if now >= deadline:
                        return "the time limit passed mid-body", got
                    if now - window_start >= _BLOB_SLOW_WINDOW_S:
                        remaining = None if blob.total is None else blob.total - blob.received
                        if window_bytes < _BLOB_SLOW_MIN_BYTES and (remaining is None or remaining > _BLOB_SLOW_MIN_REMAINING):
                            return f"dropped a slow connection ({window_bytes} bytes in {now - window_start:.0f}s)", got
                        window_start, window_bytes = now, 0
            except (OSError, http.client.HTTPException) as exc:
                return f"the connection broke ({exc or type(exc).__name__})", got

        if blob.total is not None and blob.received < blob.total:
            return f"the body ended early at {blob.progress()}", got
        if blob.total is not None and blob.received > blob.total:
            problem = f"the body ran past the {blob.total}-byte blob size"
        elif "sha256:" + blob.hasher.hexdigest() == digest:
            return None, got
        else:
            problem = f"the {blob.received}-byte body did not match the digest"
        blob.start_over()
        return problem, got


class _BlobDownload:
    """The bytes of one blob received so far and their running sha256."""

    def __init__(self, payload: BinaryIO, size: int | None) -> None:
        self.payload = payload
        self.total = size
        self.received = 0
        self.hasher = hashlib.sha256()

    def append(self, chunk: bytes) -> None:
        self.payload.write(chunk)
        self.hasher.update(chunk)
        self.received += len(chunk)

    def start_over(self) -> None:
        self.payload.seek(0)
        self.payload.truncate(0)
        self.hasher = hashlib.sha256()
        self.received = 0

    def progress(self) -> str:
        return f"{self.received} of {self.total if self.total is not None else 'unknown'} bytes"


def _json_object(data: bytes, what: str) -> dict[str, Any]:
    try:
        value = json.loads(data.decode("utf-8"))
    except (UnicodeDecodeError, json.JSONDecodeError) as exc:
        raise RegistryError(f"{what} is not valid JSON") from exc
    if not isinstance(value, dict):
        raise RegistryError(f"{what} must be a JSON object")
    return value


def _descriptor(value: Mapping[str, Any], *, kind: str) -> tuple[str, int]:
    """(digest, size) of an OCI descriptor."""
    try:
        digest = normalize_digest(str(value["digest"]))
        size = value["size"]
    except (KeyError, TypeError, ValueError) as exc:
        raise RegistryError(f"invalid OCI {kind} descriptor") from exc
    if not isinstance(size, int) or size < 0:
        raise RegistryError(f"invalid OCI {kind} descriptor size")
    return digest, size


def inspect_runtime_schema(*, registry: Registry, image_digest: str) -> dict[str, Any]:
    """Read source and schema labels from one exact OCI image.

    The labels are written by the same Release build as the image and travel in
    its config blob. Missing or malformed labels are an error: callers must
    bootstrap historical images explicitly rather than guessing metadata from a
    mutable tag or checkout.
    """

    image_digest = normalize_digest(image_digest)
    manifest_data, _ = registry.fetch_manifest(image_digest)
    manifest = _json_object(manifest_data, "OCI image manifest")
    # Buildx may return an OCI index digest even for a single-platform build.
    # Resolve that exact immutable root to its linux/amd64 child before reading
    # the config; never inspect a local checkout or a tag-selected image.
    while "config" not in manifest:
        values = manifest.get("manifests")
        if not isinstance(values, list) or not values:
            raise RegistryError(
                "selected OCI image has no platform config; bootstrap this historical image before promotion"
            )
        candidates = [
            value
            for value in values
            if isinstance(value, Mapping)
            and isinstance(value.get("platform"), Mapping)
            and value["platform"].get("os") == "linux"
            and value["platform"].get("architecture") == "amd64"
        ]
        if not candidates and len(values) == 1 and isinstance(values[0], Mapping):
            candidates = [values[0]]
        if len(candidates) != 1:
            raise RegistryError(
                "selected OCI image index has no unique linux/amd64 config; bootstrap this image before promotion"
            )
        child_digest, _child_size = _descriptor(candidates[0], kind="manifest")
        manifest_data, _ = registry.fetch_manifest(child_digest)
        manifest = _json_object(manifest_data, "OCI image platform manifest")

    config_value = manifest.get("config")
    if not isinstance(config_value, Mapping):
        raise RegistryError(
            "selected OCI image must be a platform manifest with a config descriptor; "
            "bootstrap this historical image before promotion"
        )
    config_digest, config_size = _descriptor(config_value, kind="config")
    config_blob = registry.fetch_blob(config_digest, config_size)
    try:
        if isinstance(config_blob, bytes):
            config_data = config_blob
        else:
            config_data = config_blob.read()
    finally:
        close = getattr(config_blob, "close", None)
        if callable(close):
            close()
    if not isinstance(config_data, bytes) or len(config_data) != config_size:
        raise RegistryError("OCI image config size does not match its descriptor")
    if digest_bytes(config_data) != config_digest:
        raise RegistryError("OCI image config digest does not match its descriptor")
    config = _json_object(config_data, "OCI image config")
    config_section = config.get("config")
    labels = config_section.get("Labels") if isinstance(config_section, Mapping) else None
    if not isinstance(labels, Mapping):
        raise RegistryError(
            "selected OCI image has no source/schema labels; bootstrap this historical image before promotion"
        )

    source_sha = labels.get("org.opencontainers.image.revision")
    if not isinstance(source_sha, str) or not _GIT_SHA_RE.fullmatch(source_sha.strip().lower()):
        raise RegistryError(
            "selected OCI image has no full source revision label; bootstrap this historical image before promotion"
        )
    label_names = {
        "schema_version": "org.longhouse.catalog-schema.version",
        "schema_min_reader": "org.longhouse.catalog-schema.min-reader",
        "schema_max_reader": "org.longhouse.catalog-schema.max-reader",
    }
    result: dict[str, Any] = {
        "image_digest": image_digest,
        "source_sha": source_sha.strip().lower(),
    }
    for field, label in label_names.items():
        value = labels.get(label)
        if not isinstance(value, str) or not value.isdigit():
            raise RegistryError(
                f"selected OCI image has no numeric {label} label; "
                "bootstrap this historical image before promotion"
            )
        result[field] = int(value, 10)
    return result


def _env_first(*names: str) -> str | None:
    for name in names:
        value = os.environ.get(name)
        if value:
            return value
    return None


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.split("\n\n")[0])
    subparsers = parser.add_subparsers(dest="command", required=True)
    inspect = subparsers.add_parser("inspect", help="print source/schema labels of a digest-qualified registry image")
    inspect.add_argument("--image", required=True, help="digest-qualified registry image reference")
    inspect.add_argument("--registry-username")
    inspect.add_argument("--registry-password")
    inspect.add_argument("--registry-token")
    args = parser.parse_args(argv)
    try:
        registry = RegistryClient(
            args.image,
            username=args.registry_username or _env_first("REGISTRY_USERNAME", "GITHUB_ACTOR"),
            password=args.registry_password or _env_first("REGISTRY_PASSWORD", "GITHUB_TOKEN"),
            token=args.registry_token or _env_first("REGISTRY_TOKEN"),
        )
        result = inspect_runtime_schema(registry=registry, image_digest=registry.image_digest)
    except RegistryError as exc:
        print(f"oci-registry: ERROR: {exc}", file=sys.stderr)
        return 1
    print(json.dumps(result, sort_keys=True))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
