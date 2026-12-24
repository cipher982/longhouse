"""One request to the control plane in CONTROL_PLANE_URL, for the release scripts. Standard library only."""

from __future__ import annotations

import json
import os
import sys
import time
import urllib.error
import urllib.request
from typing import Any

# The control plane restarts when its own lane deploys: a Cloudflare 502 for up to a minute and a half. A release job
# that met one failed outright (2026-12-08, Hosted Live QA: "instance list: HTTP 502"), so a call that is safe to
# repeat is retried through it. 0 is "no answer at all".
UNAVAILABLE = frozenset({0, 502, 503, 504, 520, 521, 522, 523, 524})
RETRY_SECONDS = 180.0
RETRY_DELAY_MAX = 20.0


class ControlPlaneError(Exception):
    pass


def base_url() -> str:
    base = os.environ.get("CONTROL_PLANE_URL", "").rstrip("/")
    if not base or not os.environ.get("CONTROL_PLANE_ADMIN_TOKEN"):
        raise ControlPlaneError("CONTROL_PLANE_URL and CONTROL_PLANE_ADMIN_TOKEN are required")
    return base


def call(method: str, path: str, body: dict | None = None, *, timeout: float = 60.0, repeatable: bool | None = None) -> tuple[int, Any]:
    """(HTTP status, JSON body). `repeatable` (default: a GET) is retried while the control plane is unavailable."""
    repeatable = method == "GET" if repeatable is None else repeatable
    waited, delay = 0.0, 2.0
    while True:
        status, payload = _once(method, path, body, timeout)
        if not repeatable or status not in UNAVAILABLE or waited >= RETRY_SECONDS:
            return status, payload
        print(f"control plane: {method} {path}: HTTP {status}; retrying in {delay:.0f}s", file=sys.stderr)
        time.sleep(delay)
        waited += delay
        delay = min(delay * 2, RETRY_DELAY_MAX)


def get(path: str) -> Any:
    status, body = call("GET", path)
    if status != 200:
        raise ControlPlaneError(f"GET {path}: HTTP {status} {body}")
    return body


def _once(method: str, path: str, body: dict | None, timeout: float) -> tuple[int, Any]:
    request = urllib.request.Request(
        base_url() + path,
        data=json.dumps(body).encode() if body is not None else None,
        method=method,
        headers={
            "X-Admin-Token": os.environ["CONTROL_PLANE_ADMIN_TOKEN"],
            "Content-Type": "application/json",
            "User-Agent": "longhouse-release/1",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:  # noqa: S310 - the configured control plane
            raw = response.read()
            return response.status, (json.loads(raw) if raw else {})
    except urllib.error.HTTPError as exc:
        raw = exc.read()
        try:
            return exc.code, json.loads(raw) if raw else {}
        except ValueError:
            return exc.code, {"detail": raw.decode(errors="replace")[:300]}
    except (OSError, ValueError) as exc:
        return 0, {"detail": f"{type(exc).__name__}: {exc}"}
