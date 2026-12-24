#!/usr/bin/env python3
"""Move one hosted server, and every tenant on it, to a runtime image, and wait until the control plane says how it went.

  server_deploy.py --server canary|dogfood|customers --image REPO@sha256:DIGEST --sha COMMIT --reason TEXT
                   [--schema-affecting] [--rollback] [--timeout SECONDS]

The control plane (CONTROL_PLANE_URL, CONTROL_PLANE_ADMIN_TOKEN) does the move: it stops the server, starts the new
image, opens every tenant, and puts the old image (and, with --schema-affecting, the old databases) back if any of
them does not serve. This only asks and watches. A server already running the image is left alone, except by
--rollback, which also skips the control plane's quiet period and soak rule.

Exit 0 when the server runs the image, 1 otherwise.
"""

from __future__ import annotations

import argparse
import re
import sys
import time
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import control_plane_api as control_plane  # noqa: E402

OPEN = ("queued", "running")
# Covers the control plane's 15-minute quiet period between deployments of one server, then the move itself.
DEFAULT_TIMEOUT = 1800.0
POLL_SECONDS = 5.0


def runs_already(server: dict[str, Any], image: str) -> bool:
    last = server.get("deployment")
    return server["image"] == image and (last is None or last["status"] not in OPEN)


def deploy(server: str, *, image: str, sha: str, reason: str, schema_affecting: bool = False, rollback: bool = False,
           timeout: float = DEFAULT_TIMEOUT) -> None:
    path = f"/api/servers/{server}"
    if not rollback and runs_already(control_plane.get(path), image):
        print(f"{server} already runs {image}")
        return
    # Safe to repeat: asking again for the image that is on its way returns the same deployment.
    status, answer = control_plane.call("POST", f"{path}/deployments", {
        "image": image, "source_sha": sha, "reason": reason, "schema_affecting": schema_affecting, "rollback": rollback,
    }, repeatable=True)
    if status != 202:
        raise control_plane.ControlPlaneError(f"the control plane refused the deployment: HTTP {status} {answer}")
    print(f"deployment {answer['id']} of {server}: {image}", flush=True)
    deadline, seen = time.monotonic() + timeout, ""
    while answer["status"] in OPEN:
        if answer["status"] != seen:
            seen = answer["status"]
            print(f"  {seen}", flush=True)
        if time.monotonic() > deadline:
            raise control_plane.ControlPlaneError(f"deployment {answer['id']} is still {seen} after {timeout:.0f}s; the control plane goes on with it")
        time.sleep(POLL_SECONDS)
        answer = control_plane.get(f"{path}/deployments/{answer['id']}")
    if answer["status"] != "succeeded":
        raise control_plane.ControlPlaneError(f"deployment {answer['id']} {answer['status']}: {answer.get('error') or 'a newer deployment replaced it'}")
    print("  succeeded", flush=True)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--server", required=True)
    parser.add_argument("--image", required=True)
    parser.add_argument("--sha", required=True)
    parser.add_argument("--reason", required=True)
    parser.add_argument("--schema-affecting", action="store_true")
    parser.add_argument("--rollback", action="store_true")
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT)
    args = parser.parse_args(argv)
    if not re.fullmatch(r"\S+@sha256:[0-9a-f]{64}", args.image):
        parser.error("--image must be REPO@sha256:DIGEST")
    if not re.fullmatch(r"[0-9a-f]{40}", args.sha):
        parser.error("--sha must be a full commit SHA")
    try:
        deploy(args.server, image=args.image, sha=args.sha, reason=args.reason, schema_affecting=args.schema_affecting,
               rollback=args.rollback, timeout=args.timeout)
    except control_plane.ControlPlaneError as exc:
        print(f"server_deploy: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
