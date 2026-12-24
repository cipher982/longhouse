#!/usr/bin/env python3
"""The canary tenant and the disposable test tenants of the canary control plane, for the release workflows.

  canary_tenant.py resolve                                     print the canary tenant's subdomain
  canary_tenant.py create --prefix release-canary|rh           create a tenant, wait until it serves, print its subdomain
  canary_tenant.py deprovision --subdomain S [--wait SECONDS]  ask for the tenant to be removed
  canary_tenant.py mint --subdomain S --device-id D [--github-env NAME [--also NAME2 ...]]
                                                               mint a device token (printed as "<id><TAB><token>"; with
                                                               --github-env it is masked and exported to the NEXT step as
                                                               NAME (and each --also name) and NAME_ID)
  canary_tenant.py mint-browser-session --subdomain S [--github-env NAME]
                                                               mint a short-lived __Host-lh_session cookie for the
                                                               tenant owner (printed as "<cookie_name><TAB><token>"; with
                                                               --github-env it is masked and exported to the NEXT step as
                                                               NAME)
  canary_tenant.py revoke --subdomain S --token-id ID

CONTROL_PLANE_URL and CONTROL_PLANE_ADMIN_TOKEN name the canary control plane. This tool refuses to run against the
production control plane and refuses every tenant that is not `release-canary-*` or `rh-*`: it can never touch david010.

The canary is the newest active `release-canary-*` tenant. A tenant row's subdomain is unique for good (a deprovisioned
name is burned), so replacing the canary means a new name; every job asks `resolve` instead of trusting a variable.
It runs whatever image the server named `canary` runs: deployments are the server's (server_deploy.py), never a tenant's.
Device tokens come from the control plane's CI route (control-plane API.md, "CI test tenants"), because a hosted tenant
has no password login and only a signed-in owner can mint one: each job mints its own token and revokes it at the end,
so no tenant credential lives in a repository secret.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
import time
import urllib.error
import urllib.parse
import urllib.request
from datetime import datetime
from datetime import timezone
from pathlib import Path
from typing import Any

sys.path.insert(0, str(Path(__file__).resolve().parent))
import control_plane_api  # noqa: E402

PRODUCTION_CONTROL_PLANE = "https://control.longhouse.ai"
CANARY_PREFIX = "release-canary-"
TEST_TENANT = re.compile(r"^(release-canary-[a-z0-9-]+|rh-[a-z0-9-]+)$")
NEVER = {"david010", "demo"}
EMAIL_DOMAIN = "drose.io"


class ToolError(control_plane_api.ControlPlaneError):
    pass


def refuse_unless_test_tenant(subdomain: str) -> str:
    name = (subdomain or "").strip().lower()
    if name in NEVER or not TEST_TENANT.match(name):
        raise ToolError(f"refusing {name!r}: only release-canary-* and rh-* tenants of the canary control plane")
    return name


def api(method: str, path: str, body: dict | None = None, **kwargs: Any) -> tuple[int, Any]:
    if control_plane_api.base_url() == PRODUCTION_CONTROL_PLANE:
        raise ToolError("refusing the production control plane")
    return control_plane_api.call(method, path, body, **kwargs)


def instances() -> list[dict[str, Any]]:
    status, body = api("GET", "/api/instances?limit=200")
    if status != 200:
        raise ToolError(f"instance list: HTTP {status} {body}")
    return body.get("instances", [])


def pick_canary(rows: list[dict[str, Any]]) -> str:
    active = [row for row in rows if row.get("status") == "active" and str(row.get("subdomain", "")).startswith(CANARY_PREFIX)]
    if not active:
        raise ToolError("no active release-canary-* tenant on the canary control plane")
    return max(active, key=lambda row: row["id"])["subdomain"]


def new_name(prefix: str, now: datetime | None = None) -> str:
    stamp = (now or datetime.now(timezone.utc)).strftime("%y%m%d%H%M%S")
    return f"{CANARY_PREFIX}{stamp}" if prefix == "release-canary" else f"rh-{stamp}{os.urandom(2).hex()}"


def row_for(subdomain: str) -> dict[str, Any] | None:
    return next((row for row in instances() if row.get("subdomain") == subdomain), None)


def create(prefix: str, timeout: float = 600.0, sleep: float = 5.0) -> str:
    """Create a test tenant and wait until it serves. The name is exported (CREATED_TENANT) the moment the control plane
    accepted it, so a caller's cleanup step can find a tenant that never became ready; one that does not become ready
    is deprovisioned here as well."""
    if prefix not in ("release-canary", "rh"):
        raise ToolError("prefix must be release-canary or rh")
    name = refuse_unless_test_tenant(new_name(prefix))
    status, body = api("POST", "/api/instances", {"email": f"{name}@{EMAIL_DOMAIN}", "subdomain": name, "plan": "starter"})
    if status not in (200, 201):
        raise ToolError(f"create {name}: HTTP {status} {body}")
    export_env({"CREATED_TENANT": name})
    try:
        deadline = time.monotonic() + timeout
        while time.monotonic() < deadline:
            row = row_for(name)
            if row and row.get("status") == "active":
                status, _ = fetch_status(f"https://{name}.longhouse.ai/api/readyz")
                if status == 200:
                    return name
            if row and row.get("status") in ("failed", "deprovisioned"):
                raise ToolError(f"{name} ended {row['status']}: {row.get('provisioning_error')}")
            time.sleep(sleep)
        raise ToolError(f"{name} did not become ready within {timeout:.0f}s")
    except ToolError:
        try:
            deprovision(name)
        except ToolError:
            pass
        raise


def fetch_status(url: str, timeout: float = 10.0) -> tuple[int, str]:
    try:
        with urllib.request.urlopen(urllib.request.Request(url, headers={"User-Agent": "longhouse-release/1"}), timeout=timeout) as r:  # noqa: S310
            return r.status, ""
    except urllib.error.HTTPError as exc:
        return exc.code, ""
    except OSError as exc:
        return 0, type(exc).__name__


def deprovision(subdomain: str, wait: float = 0.0, sleep: float = 5.0) -> None:
    name = refuse_unless_test_tenant(subdomain)
    row = row_for(name)
    if row is None:
        raise ToolError(f"no tenant {name}")
    if row.get("status") != "deprovisioned" or not row.get("data_erased_at"):
        status, body = api("POST", f"/api/instances/{row['id']}/deprovision")
        if status != 200:
            raise ToolError(f"deprovision {name}: HTTP {status} {body}")
    deadline = time.monotonic() + wait
    while time.monotonic() < deadline:
        row = row_for(name) or {}
        if row.get("data_erased_at"):
            return
        time.sleep(sleep)
    if wait:
        raise ToolError(f"{name} was not erased within {wait:.0f}s (deprovision stays requested; the worker finishes it)")


def mint(subdomain: str, device_id: str) -> tuple[str, str]:
    name = refuse_unless_test_tenant(subdomain)
    # A repeated mint only leaves a spare token on a test tenant, so it may ride out a control-plane restart.
    status, body = api("POST", "/api/ci/device-tokens", {"subdomain": name, "device_id": device_id}, timeout=90, repeatable=True)
    if status != 200 or not str(body.get("token", "")).startswith("zdt_"):
        raise ToolError(f"mint a device token for {name}: HTTP {status} {body.get('detail', body)}")
    return str(body["id"]), body["token"]


def mint_browser_session(subdomain: str) -> tuple[str, str]:
    """(cookie name, token) of a short-lived browser session of the tenant's owner."""
    name = refuse_unless_test_tenant(subdomain)
    status, body = api("POST", "/api/ci/browser-session", {"subdomain": name}, timeout=90, repeatable=True)
    if status != 200 or not body.get("token"):
        raise ToolError(f"mint a browser session for {name}: HTTP {status} {body.get('detail', body)}")
    return body["cookie_name"], body["token"]


def revoke(subdomain: str, token_id: str) -> None:
    name = refuse_unless_test_tenant(subdomain)
    status, body = api("DELETE", f"/api/ci/device-tokens/{urllib.parse.quote(token_id)}?subdomain={name}", timeout=90)
    if status not in (200, 204):
        raise ToolError(f"revoke {token_id} on {name}: HTTP {status} {body}")


# --- command line ----------------------------------------------------------------------------------------------------


def export_env(pairs: dict[str, str]) -> None:
    target = os.environ.get("GITHUB_ENV")
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            for key, value in pairs.items():
                handle.write(f"{key}={value}\n")


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    sub.add_parser("resolve")
    p = sub.add_parser("create")
    p.add_argument("--prefix", required=True)
    p = sub.add_parser("deprovision")
    p.add_argument("--subdomain", required=True)
    p.add_argument("--wait", type=float, default=0.0)
    p = sub.add_parser("mint")
    p.add_argument("--subdomain", required=True)
    p.add_argument("--device-id", required=True)
    p.add_argument("--github-env", default="")
    p.add_argument("--also", action="append", default=[])
    p = sub.add_parser("mint-browser-session")
    p.add_argument("--subdomain", required=True)
    p.add_argument("--github-env", default="")
    p = sub.add_parser("revoke")
    p.add_argument("--subdomain", required=True)
    p.add_argument("--token-id", required=True)
    args = parser.parse_args(argv)
    try:
        if args.command == "resolve":
            print(refuse_unless_test_tenant(pick_canary(instances())))
        elif args.command == "create":
            print(create(args.prefix))
        elif args.command == "deprovision":
            deprovision(args.subdomain, args.wait)
        elif args.command == "mint":
            token_id, token = mint(args.subdomain, args.device_id)
            if args.github_env:
                print(f"::add-mask::{token}")
                export_env({args.github_env: token, f"{args.github_env}_ID": token_id, **{name: token for name in args.also}})
            else:
                print(f"{token_id}\t{token}")
        elif args.command == "mint-browser-session":
            cookie_name, token = mint_browser_session(args.subdomain)
            if args.github_env:
                print(f"::add-mask::{token}")
                export_env({args.github_env: token})
            else:
                print(f"{cookie_name}\t{token}")
        elif args.command == "revoke":
            revoke(args.subdomain, args.token_id)
    except control_plane_api.ControlPlaneError as exc:
        print(f"canary_tenant: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
