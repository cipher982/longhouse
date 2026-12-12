#!/usr/bin/env python3
"""The canary tenant and the disposable test tenants of the canary control plane, for the release workflows.

  canary_tenant.py resolve [--default NAME]                    print the canary tenant's subdomain
  canary_tenant.py create --prefix release-canary|rh           create a tenant, wait until it serves, print its subdomain
  canary_tenant.py deprovision --subdomain S [--wait SECONDS]  ask for the tenant to be removed
  canary_tenant.py mint --subdomain S --device-id D [--github-env NAME [--also NAME2 ...]]
                                                               mint a device token (printed as "<id><TAB><token>"; with
                                                               --github-env it is masked and exported to the NEXT step as
                                                               NAME (and each --also name) and NAME_ID)
  canary_tenant.py mint-browser-session --subdomain S [--github-env NAME]
                                                               mint a short-lived RS256 __Host-lh_session cookie for the
                                                               tenant owner (printed as "<cookie_name><TAB><token>"; with
                                                               --github-env it is masked and exported to the NEXT step as
                                                               NAME). Exits 0 without exporting if the canary control plane
                                                               does not serve /api/ci/browser-session yet (404 Not Found).
  canary_tenant.py revoke --subdomain S --token-id ID
  canary_tenant.py heal --subdomain S --log FILE [--run-url URL]
                                                               the canary deploy failed: record the evidence, raise an
                                                               ops alert, and, when the failure was the infrastructure's,
                                                               replace the tenant (exit 0, new name on stdout and in
                                                               $GITHUB_ENV as INSTANCE_SUBDOMAIN); any other failure
                                                               exits 1 and nothing is touched

CONTROL_PLANE_URL and CONTROL_PLANE_ADMIN_TOKEN name the canary control plane. This tool refuses to run against the
production control plane and refuses every tenant that is not `release-canary-*` or `rh-*`: it can never touch david010.

The canary is the newest active `release-canary-*` tenant. A tenant row's subdomain is unique for good (a deprovisioned
name is burned), so replacing the canary means a new name; every job asks `resolve` instead of trusting a variable.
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

PRODUCTION_CONTROL_PLANE = "https://control.longhouse.ai"
CANARY_PREFIX = "release-canary-"
TEST_TENANT = re.compile(r"^(release-canary-[a-z0-9-]+|rh-[a-z0-9-]+)$")
NEVER = {"david010", "demo"}
EMAIL_DOMAIN = "drose.io"

# A failed canary deploy is the infrastructure's when the control plane's own record says the host agent, the
# deployment target or the tenant could not be reached or driven: not when the image failed its readiness check, was
# rolled back, or was superseded by a newer deployment.
INFRASTRUCTURE_PATTERNS = (
    r"timed? ?out",
    r"\bpaused\b",
    r"not eligible",
    r"host.agent",
    r"unreachable",
    r"connection (refused|reset|aborted)",
    r"remote ?disconnected",
    r"\bHTTP (000|50[234])\b",
    r"temporarily unavailable",
    r"no healthy",
)
IMAGE_PATTERNS = (r"rolled.?back", r"readiness", r"unhealthy after", r"migration (failed|error)", r"superseded")


class ToolError(Exception):
    pass


def refuse_unless_test_tenant(subdomain: str) -> str:
    name = (subdomain or "").strip().lower()
    if name in NEVER or not TEST_TENANT.match(name):
        raise ToolError(f"refusing {name!r}: only release-canary-* and rh-* tenants of the canary control plane")
    return name


def control_plane() -> tuple[str, str]:
    base = os.environ.get("CONTROL_PLANE_URL", "").rstrip("/")
    token = os.environ.get("CONTROL_PLANE_ADMIN_TOKEN", "")
    if not base or not token:
        raise ToolError("CONTROL_PLANE_URL and CONTROL_PLANE_ADMIN_TOKEN are required")
    if base == PRODUCTION_CONTROL_PLANE:
        raise ToolError("refusing the production control plane")
    return base, token


# The canary control plane restarts when its own lane deploys (a Cloudflare 502 for about a minute). A release job
# that resolved the canary during one failed outright (2026-12-08, Hosted Live QA: "instance list: HTTP 502"). Reads
# are retried through such a window; writes are not, since a write that landed must not be repeated blindly.
CONTROL_PLANE_UNAVAILABLE = frozenset({0, 502, 503, 504})
READ_RETRY_SECONDS = 180.0
READ_RETRY_DELAY_MAX = 20.0


def api(method: str, path: str, body: dict | None = None, timeout: float = 60.0) -> tuple[int, Any]:
    waited, delay = 0.0, 2.0
    while True:
        status, payload = _api_once(method, path, body, timeout)
        if method != "GET" or status not in CONTROL_PLANE_UNAVAILABLE or waited >= READ_RETRY_SECONDS:
            return status, payload
        print(f"canary_tenant: {method} {path}: HTTP {status}; control plane unavailable, retrying in {delay:.0f}s", file=sys.stderr)
        time.sleep(delay)
        waited += delay
        delay = min(delay * 2, READ_RETRY_DELAY_MAX, max(READ_RETRY_SECONDS - waited, 1.0))


def _api_once(method: str, path: str, body: dict | None, timeout: float) -> tuple[int, Any]:
    base, token = control_plane()
    data = json.dumps(body).encode() if body is not None else None
    request = urllib.request.Request(
        base + path,
        data=data,
        method=method,
        headers={"X-Admin-Token": token, "Content-Type": "application/json", "User-Agent": "longhouse-release/1"},
    )
    try:
        with urllib.request.urlopen(request, timeout=timeout) as response:  # noqa: S310 - the canary control plane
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


def instances() -> list[dict[str, Any]]:
    status, body = api("GET", "/api/instances?limit=200")
    if status != 200:
        raise ToolError(f"instance list: HTTP {status} {body}")
    return body.get("instances", [])


def pick_canary(rows: list[dict[str, Any]], default: str = "") -> str:
    active = [row for row in rows if row.get("status") == "active" and str(row.get("subdomain", "")).startswith(CANARY_PREFIX)]
    if active:
        return max(active, key=lambda row: row["id"])["subdomain"]
    if default and any(row.get("subdomain") == default and row.get("status") == "active" for row in rows):
        return default
    raise ToolError("no active release-canary-* tenant on the canary control plane")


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
    last, waited, attempt = "", 0.0, 0
    # A repeated mint only leaves a spare token on a test tenant, so a mint, unlike other writes, rides out a
    # control-plane restart the way reads do (READ_RETRY_SECONDS); any other failure gets three tries.
    while True:
        status, body = api("POST", "/api/ci/device-tokens", {"subdomain": name, "device_id": device_id}, timeout=90)
        if status == 200 and str(body.get("token", "")).startswith("zdt_"):
            return str(body["id"]), body["token"]
        last = f"HTTP {status} {body.get('detail', body)}"
        attempt += 1
        if status in (403, 404):  # not enabled here, or not an active test tenant: waiting changes nothing
            break
        if (attempt >= 3 and status not in CONTROL_PLANE_UNAVAILABLE) or waited >= READ_RETRY_SECONDS:
            break
        delay = min(5.0 * attempt, READ_RETRY_DELAY_MAX)
        time.sleep(delay)
        waited += delay
    raise ToolError(f"mint a device token for {name}: {last}")


def mint_browser_session(subdomain: str) -> tuple[str, str] | None:
    """Mint a short-lived RS256 browser session cookie for a CI test tenant.

    Returns ``(cookie_name, token)``. During rollout before the canary control plane serves
    ``POST /api/ci/browser-session``, FastAPI's missing-route 404 (``{"detail": "Not Found"}``)
    logs a warning and returns ``None`` so releases stay green until the control plane updates.
    Any explicit refusal (403, disabled route 404, missing tenant 404, 5xx) still fails hard.
    """
    name = refuse_unless_test_tenant(subdomain)
    last, waited, attempt = "", 0.0, 0
    while True:
        status, body = api("POST", "/api/ci/browser-session", {"subdomain": name}, timeout=90)
        token = str(body.get("token", "")) if isinstance(body, dict) else ""
        cookie_name = str(body.get("cookie_name", "__Host-lh_session")) if isinstance(body, dict) else "__Host-lh_session"
        if status == 200 and token.count(".") == 2:
            return cookie_name, token
        if status == 404 and isinstance(body, dict) and body.get("detail") == "Not Found":
            print(
                "canary_tenant: POST /api/ci/browser-session returned 404 Not Found "
                "(canary control plane does not serve this route yet); skipping browser-session mint",
                file=sys.stderr,
            )
            return None
        last = f"HTTP {status} {body.get('detail', body) if isinstance(body, dict) else body}"
        attempt += 1
        if status in (403, 404):
            break
        if (attempt >= 3 and status not in CONTROL_PLANE_UNAVAILABLE) or waited >= READ_RETRY_SECONDS:
            break
        delay = min(5.0 * attempt, READ_RETRY_DELAY_MAX)
        time.sleep(delay)
        waited += delay
    raise ToolError(f"mint a browser session for {name}: {last}")


def revoke(subdomain: str, token_id: str) -> None:
    name = refuse_unless_test_tenant(subdomain)
    status, body = api("DELETE", f"/api/ci/device-tokens/{urllib.parse.quote(token_id)}?subdomain={name}", timeout=90)
    if status not in (200, 204):
        raise ToolError(f"revoke {token_id} on {name}: HTTP {status} {body}")


# --- heal ------------------------------------------------------------------------------------------------------------


def deployment_id_from(log: str) -> str:
    found = re.findall(r"durable deployment (d-[0-9a-z-]+)", log) or re.findall(r"Deployment (d-[0-9a-z-]+)", log)
    return found[-1] if found else ""


def failure_text(detail: dict[str, Any], log: str) -> str:
    """Everything the control plane and the deploy log say about why the deployment failed."""
    parts = [str(detail.get("status", ""))]
    for target in detail.get("targets", []) or []:
        parts += [str(target.get("deploy_state", "")), str(target.get("skip_reason") or "")]
    for evidence in detail.get("target_evidence", []) or []:
        parts += [str(evidence.get("disposition", "")), str(evidence.get("error") or ""), str(evidence.get("phase") or "")]
    return " ".join(parts + [log[-4000:]])


def is_infrastructure_failure(text: str) -> bool:
    if any(re.search(pattern, text, re.IGNORECASE) for pattern in IMAGE_PATTERNS):
        return False
    return any(re.search(pattern, text, re.IGNORECASE) for pattern in INFRASTRUCTURE_PATTERNS)


def summary(text: str) -> None:
    print(text, flush=True)
    target = os.environ.get("GITHUB_STEP_SUMMARY")
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(text + "\n")


def heal(subdomain: str, log_path: str, run_url: str = "") -> str:
    name = refuse_unless_test_tenant(subdomain)
    if not name.startswith(CANARY_PREFIX):
        raise ToolError("heal replaces the canary only")
    log = Path(log_path).read_text(encoding="utf-8", errors="replace") if Path(log_path).exists() else ""
    deployment_id = deployment_id_from(log)
    detail: dict[str, Any] = {}
    if deployment_id:
        status, body = api("GET", f"/api/deployments/{deployment_id}")
        detail = body if status == 200 and isinstance(body, dict) else {}
    # The control plane's own record decides; the log is only the evidence when no deployment was ever recorded.
    text = failure_text(detail, "" if detail else log)
    excerpt = "\n".join(log.strip().splitlines()[-30:])
    errors = "; ".join(str(e.get("error")) for e in detail.get("target_evidence", []) or [] if e.get("error"))
    summary(f"### Canary deploy to {name} failed\n- deployment: `{deployment_id or 'none was submitted'}` "
            f"(status {detail.get('status', 'unknown')})\n- control plane error: {errors[:600] or 'none recorded'}\n"
            f"- failed targets: {json.dumps(detail.get('failed_instances', []))[:600]}\n```\n{excerpt}\n```")
    infrastructure = is_infrastructure_failure(text)
    from release_health import alert as raise_alert  # noqa: PLC0415 - sibling script, imported only when needed

    class Args:
        pass

    args = Args()
    args.subdomain, args.check, args.status = name, "release_canary_heal", "critical"
    args.title = f"Canary deploy failed on {name}" + (" (infrastructure: replacing the tenant)" if infrastructure else "")
    args.body = f"deployment {deployment_id or 'none'}: {text[:1500]} {run_url}"
    raise_alert(args)  # best effort by design: it reports and returns 0
    if not infrastructure:
        summary("- not replacing the tenant: the failure does not look like the infrastructure's (the image, a rollback or a "
                "newer deployment); the job fails")
        raise ToolError("canary deploy failed for a reason other than the infrastructure")
    # Create and verify the replacement first: a failure here leaves the old canary in place, never none at all.
    summary(f"- infrastructure failure: creating a new canary tenant, then deprovisioning {name}, once")
    fresh = create("release-canary")
    deprovision(name)  # asks for removal; the worker erases it, nothing here waits on that
    summary(f"- new canary tenant: `{fresh}` (set the repository variable HOSTED_CANARY_SUBDOMAIN to it); the deploy is retried once on it")
    return fresh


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
    p = sub.add_parser("resolve")
    p.add_argument("--default", default="")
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
    p = sub.add_parser("heal")
    p.add_argument("--subdomain", required=True)
    p.add_argument("--log", required=True)
    p.add_argument("--run-url", default="")
    args = parser.parse_args(argv)
    try:
        if args.command == "resolve":
            print(refuse_unless_test_tenant(pick_canary(instances(), args.default)))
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
            minted = mint_browser_session(args.subdomain)
            if minted is not None:
                cookie_name, token = minted
                if args.github_env:
                    print(f"::add-mask::{token}")
                    export_env({args.github_env: token})
                else:
                    print(f"{cookie_name}\t{token}")
        elif args.command == "revoke":
            revoke(args.subdomain, args.token_id)
        elif args.command == "heal":
            fresh = heal(args.subdomain, args.log, args.run_url)
            export_env({"INSTANCE_SUBDOMAIN": fresh})
            print(fresh)
    except ToolError as exc:
        print(f"canary_tenant: {exc}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
