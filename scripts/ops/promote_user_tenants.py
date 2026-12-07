#!/usr/bin/env python3
"""Decisions and the rollout for the Promote User Tenants workflow (.github/workflows/promote-user-tenants.yml).

  promote_user_tenants.py gates --sha SHA [--soak-hours 24] [--max-per-day 2] [--run-id N]
  promote_user_tenants.py roll  --sha SHA --ring production|canary [--batch-size 2] [--dry-run]

`gates` refuses unless SHA has, all on exactly this commit:
  - green CI (contract-first-ci.yml);
  - a passed canary deploy and smoke (receipt `canary`) and a passed Hosted Live QA verdict (receipt `hosted-qa`), both
    written by the Release run, both on the one canary tenant;
  - a passed engine-compat receipt (previous released engine and facade against this server);
  - a successful dogfood deployment of SHA on the production control plane at least --soak-hours old, and dogfood
    still serving SHA or a descendant of it;
  - fewer than --max-per-day real promotion runs in the last 24 hours (every real run restarts user tenants).
A receipt counts only when the run that stamped it is a Release run of this repository: the object store cannot
vouch for who wrote an object (ci_receipts.py).

`roll` moves the user tenants of one ring to SHA's image, `--batch-size` at a time, and after each tenant's switch
polls GET /api/health/served (release_health.py) until the session list answers. The first failed deploy or failed
health check stops the rollout: tenants not yet reached stay on their image, tenants already moved are left where
they are (a rollback is `make rollback` or a Release rollback, a person's decision). When every tenant of the
`production` ring moved (or there were none), it then moves the control plane's default image for new signups to
SHA's digest: a pointer-only production promotion, POST /api/deployments with `production_promotion` and an
explicitly empty target list (the control plane enforces its own 24 h dogfood soak there). It touches only the control
plane in CONTROL_PLANE_URL. Rings:
  production   every active tenant on the production control plane except dogfood and demo tenants
  canary    the canary tenant on the canary control plane (the stand-in while there are no user tenants); the
               default image for new signups is not moved
--dry-run lists the plan and sends nothing.

Exit 0 on success, 1 on a refusal or a failed rollout.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import urllib.error
import urllib.request
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from typing import Any
from typing import Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
import ci_receipts  # noqa: E402
import release_plan as plan  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
REPO = plan.REPO
RELEASE_WORKFLOW_PATH = ".github/workflows/release.yml"
PROMOTE_WORKFLOW = "promote-user-tenants.yml"
IMAGE = f"ghcr.io/{REPO.split('/')[0]}/longhouse-runtime"
DEFAULT_SOAK_HOURS = 24
DEFAULT_MAX_PER_DAY = 2


class Refused(Exception):
    pass


def utcnow() -> datetime:
    return datetime.now(timezone.utc)


def parse_time(value: str) -> datetime:
    parsed = datetime.fromisoformat(value.replace("Z", "+00:00"))
    return parsed if parsed.tzinfo else parsed.replace(tzinfo=timezone.utc)


# --- gates -----------------------------------------------------------------------------------------------------------


def receipt_from_release(kind: str, sha: str, *, store: Any, github: Callable[..., Any]) -> dict[str, Any] | None:
    """The newest receipt of `kind` for `sha` whose stamping run is a Release run of this repository, or None."""
    for receipt in store.instances(kind, sha):  # newest first
        run = github("api", f"repos/{REPO}/actions/runs/{receipt.run_id}")
        if (run or {}).get("path") == RELEASE_WORKFLOW_PATH and ((run or {}).get("repository") or {}).get("full_name") == REPO:
            body = receipt.json("receipt.json")
            if not isinstance(body, dict):
                raise ci_receipts.ReceiptUnreadable(f"receipt {kind}/{sha}/{receipt.instance}/receipt.json is not a JSON object")
            return {"run_id": receipt.run_id, "attempt": receipt.attempt, "body": body}
    return None


def soak_evidence(deployments: list[dict[str, Any]], sha: str, now: datetime) -> tuple[datetime | None, float]:
    """(when dogfood first finished deploying `sha`, hours since), from the control plane's deployment list."""
    done = [
        parse_time(d["completed_at"])
        for d in deployments
        if d.get("source_sha") == sha and d.get("status") == "success" and d.get("completed_at")
    ]
    if not done:
        return None, 0.0
    first = min(done)
    return first, (now - first).total_seconds() / 3600


def recent_real_runs(runs: list[dict[str, Any]], now: datetime, current_run_id: int | None) -> list[dict[str, Any]]:
    """Promotion runs in the last 24 hours that restarted tenants: not dry runs, not this run, not cancelled."""
    cutoff = now - timedelta(hours=24)
    return [
        run
        for run in runs
        if run.get("id") != current_run_id
        and "dry run" not in (run.get("display_title") or "").lower()
        and run.get("conclusion") != "cancelled"
        and parse_time(run["created_at"]) >= cutoff
    ]


def check_gates(
    sha: str,
    *,
    soak_hours: float,
    max_per_day: int,
    current_run_id: int | None,
    now: datetime,
    store: Any,
    github: Callable[..., Any],
    deployments: Callable[[], list[dict[str, Any]]],
    served: Callable[[], str | None],
    is_ancestor: Callable[[str, str], bool],
) -> list[str]:
    """Every reason SHA may not be promoted (empty: it may), each naming what to run."""
    problems: list[str] = []
    if plan.ci_state(sha) != "success":
        problems.append(f"CI is not green on {sha[:12]}")
    canary = receipt_from_release("canary", sha, store=store, github=github)
    if not canary or (canary["body"] or {}).get("verdict") != "passed":
        problems.append(
            f"no passed canary deploy and smoke receipt for {sha[:12]}: run `gh workflow run release.yml -f sha={sha}`"
        )
    qa = receipt_from_release("hosted-qa", sha, store=store, github=github)
    if not qa or (qa["body"] or {}).get("verdict") != "passed":
        problems.append(
            f"no passed Hosted Live QA verdict for {sha[:12]}: run `gh workflow run release.yml -f sha={sha} -f qa=true`"
        )
    compat = receipt_from_release("engine-compat", sha, store=store, github=github)
    if not compat or (compat["body"] or {}).get("result") != "passed":
        result = (compat or {}).get("body", {}).get("result")
        problems.append(
            f"no passed engine-compat receipt for {sha[:12]}"
            + (f" (the last said {result})" if result else "")
            + f": run `gh workflow run release.yml -f sha={sha} -f engine_compat=true`"
        )
    first, hours = soak_evidence(deployments(), sha, now)
    if first is None:
        problems.append(f"dogfood has no successful deployment of {sha[:12]} in the control plane's recent history")
    elif hours < soak_hours:
        problems.append(f"{sha[:12]} has run on dogfood for {hours:.1f} h of the {soak_hours:g} h soak (since {first:%Y-%m-%d %H:%M} UTC)")
    now_serving = served()
    if now_serving is None:
        problems.append("cannot read the commit dogfood serves")
    elif now_serving != sha and not is_ancestor(sha, now_serving):
        problems.append(f"dogfood serves {now_serving[:12]}, which does not contain {sha[:12]}")
    runs = recent_real_runs(
        (github("api", f"repos/{REPO}/actions/workflows/{PROMOTE_WORKFLOW}/runs?per_page=50") or {}).get("workflow_runs") or [],
        now,
        current_run_id,
    )
    if len(runs) >= max_per_day:
        problems.append(
            f"{len(runs)} promotion runs already restarted user tenants in the last 24 h (limit {max_per_day}); "
            "the next window opens when the oldest is 24 h old"
        )
    return problems


# --- rollout ---------------------------------------------------------------------------------------------------------


def control_plane_get(path: str) -> Any:
    request = urllib.request.Request(
        os.environ["CONTROL_PLANE_URL"].rstrip("/") + path,
        headers={"X-Admin-Token": os.environ["CONTROL_PLANE_ADMIN_TOKEN"], "User-Agent": "longhouse-release/1"},
    )
    with urllib.request.urlopen(request, timeout=60) as response:  # noqa: S310 - fixed control plane URL
        return json.load(response)


def select_tenants(instances: list[dict[str, Any]], *, ring: str, excluded: set[str], allowed: set[str]) -> list[dict[str, Any]]:
    """The active tenants a ring promotes, oldest first. Dogfood and demo tenants are never in one."""
    chosen = [
        inst
        for inst in instances
        if inst.get("status") == "active"
        and inst.get("runtime_mode") != "demo"
        and inst["subdomain"].lower() not in excluded
        and (ring == "production" or inst["subdomain"].lower() in allowed)
    ]
    return sorted(chosen, key=lambda inst: inst["id"])


def batches(items: list[Any], size: int) -> list[list[Any]]:
    return [items[i : i + size] for i in range(0, len(items), size)]


def roll(
    tenants: list[dict[str, Any]],
    *,
    batch_size: int,
    deploy: Callable[[str], bool],
    healthy: Callable[[dict[str, Any]], bool],
    log: Callable[[str], None] = print,
) -> tuple[list[str], list[str]]:
    """(moved, stopped_at). Batches go one after another; within a batch every tenant is deployed and then checked.
    A failure ends the rollout after its batch has been checked, so nothing past it moves."""
    moved: list[str] = []
    for number, batch in enumerate(batches(tenants, batch_size), start=1):
        log(f"batch {number}: {', '.join(t['subdomain'] for t in batch)}")
        results = []
        for tenant in batch:
            ok = deploy(tenant["subdomain"]) and healthy(tenant)
            log(f"  {tenant['subdomain']}: {'moved and healthy' if ok else 'FAILED'}")
            results.append((tenant["subdomain"], ok))
            if ok:
                moved.append(tenant["subdomain"])
        failed = [name for name, ok in results if not ok]
        if failed:
            return moved, failed
    return moved, []


def control_plane_post(path: str, body: dict[str, Any], key: str) -> tuple[int, Any]:
    request = urllib.request.Request(
        os.environ["CONTROL_PLANE_URL"].rstrip("/") + path,
        data=json.dumps(body).encode(),
        method="POST",
        headers={
            "X-Admin-Token": os.environ["CONTROL_PLANE_ADMIN_TOKEN"],
            "Content-Type": "application/json",
            "Idempotency-Key": key,
            "User-Agent": "longhouse-release/1",
        },
    )
    try:
        with urllib.request.urlopen(request, timeout=120) as response:  # noqa: S310 - fixed control plane URL
            return response.status, json.load(response)
    except urllib.error.HTTPError as exc:
        try:
            return exc.code, json.load(exc)
        except ValueError:
            return exc.code, {}


def image_digest(sha: str) -> str:
    """IMAGE@sha256:... of the image Release built for SHA (the tag is looked up once; the pointer stores the digest)."""
    out = subprocess.run(
        ["docker", "buildx", "imagetools", "inspect", f"{IMAGE}:{sha}", "--format", "{{.Manifest.Digest}}"],
        capture_output=True, text=True,
    )
    digest = out.stdout.strip()
    if out.returncode != 0 or not re.fullmatch(r"sha256:[0-9a-f]{64}", digest):
        raise RuntimeError(f"cannot resolve {IMAGE}:{sha} to a digest: {out.stderr.strip()[:200]}")
    return f"{IMAGE}@{digest}"


def move_default_pointer(
    sha: str,
    *,
    post: Callable[[str, dict[str, Any], str], tuple[int, Any]],
    resolve: Callable[[str], str],
    run_id: str,
    attempt: str,
    run_number: int,
) -> str:
    """Point new signups at SHA's image: a pointer-only production promotion (no targets). Returns the image moved to."""
    image = resolve(sha)
    status, body = post(
        "/api/deployments",
        {
            "image": image,
            "production_promotion": True,
            "ready": True,
            "target_subdomains": [],
            "source_sha": sha,
            "source_workflow": "Promote User Tenants",
            "source_order": run_number,
            "qualification_id": f"promote-{run_id}-{attempt}",
            "reason": f"default image for new signups moves to the promoted {sha}",
        },
        f"promote-{run_id}-{attempt}-default-pointer",
    )
    if status != 200 or body.get("status") != "success":
        raise RuntimeError(f"the control plane did not move the new-signup default to {image}: HTTP {status} {body}")
    return image


def deploy_tenant(subdomain: str, sha: str) -> bool:
    env = {
        **os.environ,
        "INSTANCE_SUBDOMAIN": subdomain,
        "RUNTIME_SOURCE_SHA": sha,
        "RUNTIME_SOURCE_WORKFLOW": "Promote User Tenants",
        "RUNTIME_SOURCE_ORDER": os.environ.get("GITHUB_RUN_NUMBER", "1"),
        "RUNTIME_QUALIFICATION_ID": f"promote-{os.environ.get('GITHUB_RUN_ID', 'local')}-{os.environ.get('GITHUB_RUN_ATTEMPT', '1')}",
        "RUNTIME_DEPLOYMENT_IDEMPOTENCY_KEY": (
            f"promote-{os.environ.get('GITHUB_RUN_ID', 'local')}-{os.environ.get('GITHUB_RUN_ATTEMPT', '1')}-{subdomain}"
        ),
        "RUNTIME_DEPLOYMENT_REASON": f"user-tenant promotion of {sha}",
    }
    command = [str(ROOT / "scripts/ops/runtime-deploy.sh"), subdomain, "--docker-image", IMAGE, "--docker-tag", sha]
    return subprocess.run(command, env=env).returncode == 0


def tenant_healthy(tenant: dict[str, Any], sha: str, budget: int) -> bool:
    """The tenant serves SHA and its session list answers within `budget` seconds."""
    url = tenant["url"].rstrip("/") if tenant.get("url") else f"https://{tenant['subdomain']}.longhouse.ai"
    served = plan.served_commit(url + "/api/health")
    if served != sha:
        print(f"  {tenant['subdomain']} serves {served}, not {sha}", file=sys.stderr)
        return False
    return subprocess.run(
        [sys.executable, str(ROOT / "scripts/ops/release_health.py"), "served", "--url", url, "--budget", str(budget)]
    ).returncode == 0


# --- commands --------------------------------------------------------------------------------------------------------


def cmd_gates(args: argparse.Namespace) -> int:
    sha = plan.paths.resolve(ROOT, args.sha)
    production_url = os.environ.get("PRODUCTION_CONTROL_PLANE_URL", "https://control.longhouse.ai").rstrip("/")

    def deployments() -> list[dict[str, Any]]:
        request = urllib.request.Request(
            production_url + "/api/deployments?limit=200",
            headers={"X-Admin-Token": os.environ["PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN"], "User-Agent": "longhouse-release/1"},
        )
        with urllib.request.urlopen(request, timeout=60) as response:  # noqa: S310 - fixed control plane URL
            return json.load(response).get("deployments", [])

    problems = check_gates(
        sha,
        soak_hours=args.soak_hours,
        max_per_day=args.max_per_day,
        current_run_id=args.run_id,
        now=utcnow(),
        store=ci_receipts.store_from_environment(),
        github=plan.gh_json,
        deployments=deployments,
        served=plan.served_commit,
        is_ancestor=plan.is_ancestor,
    )
    if problems:
        print(f"promote: {sha} is not ready:", file=sys.stderr)
        for problem in problems:
            print(f"  - {problem}", file=sys.stderr)
        return 1
    print(f"promote: {sha} has green CI, a passed canary deploy and smoke, Hosted Live QA and engine-compat, has soaked {args.soak_hours:g} h on dogfood, and the daily limit allows it")
    return 0


def cmd_roll(args: argparse.Namespace) -> int:
    sha = plan.paths.resolve(ROOT, args.sha)
    excluded = {plan.DOGFOOD.lower()}
    allowed = {name.lower() for name in (os.environ.get("RING_TENANTS") or "").split(",") if name.strip()}
    if args.ring == "canary" and not allowed:
        print("promote: ring canary needs RING_TENANTS (the canary subdomain)", file=sys.stderr)
        return 1
    instances = control_plane_get("/api/instances").get("instances", [])
    tenants = select_tenants(instances, ring=args.ring, excluded=excluded, allowed=allowed)
    print(f"promote: {sha} to ring {args.ring}: {len(tenants)} tenant(s) in batches of {args.batch_size}: "
          f"{', '.join(t['subdomain'] for t in tenants) or 'none'}")
    moves_default = args.ring == "production"
    if args.dry_run:
        if moves_default:
            print(f"promote: after the last tenant moves, the default image for new signups would move to {IMAGE}:{sha[:12]} "
                  "(pointer-only production promotion)")
        print("promote: dry run, nothing sent")
        return 0
    moved: list[str] = []
    failed: list[str] = []
    if not tenants:
        print("promote: no tenants in this ring; nothing to move")
    else:
        moved, failed = roll(
            tenants,
            batch_size=args.batch_size,
            deploy=lambda subdomain: deploy_tenant(subdomain, sha),
            healthy=lambda tenant: tenant_healthy(tenant, sha, args.health_budget),
        )
    summary = os.environ.get("GITHUB_STEP_SUMMARY")
    lines = [f"### Promoted {sha[:12]} to {args.ring}", f"- moved and healthy: {', '.join(moved) or 'none'}"]
    if failed:
        left = [t["subdomain"] for t in tenants if t["subdomain"] not in moved and t["subdomain"] not in failed]
        lines += [f"- STOPPED at: {', '.join(failed)}", f"- not reached: {', '.join(left) or 'none'}"]
    print("\n".join(lines))
    if summary:
        with open(summary, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    if not failed and moves_default:
        # After the tenants' result is on record: a refusal here leaves a complete rollout and a red run.
        image = move_default_pointer(
            sha,
            post=control_plane_post,
            resolve=image_digest,
            run_id=os.environ.get("GITHUB_RUN_ID", "local"),
            attempt=os.environ.get("GITHUB_RUN_ATTEMPT", "1"),
            run_number=int(os.environ.get("GITHUB_RUN_NUMBER", "1")),
        )
        done = f"- new signups now start on `{image}`"
        print(done)
        if summary:
            with open(summary, "a", encoding="utf-8") as handle:
                handle.write(done + "\n")
    return 1 if failed else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    gates = sub.add_parser("gates")
    gates.add_argument("--sha", required=True)
    gates.add_argument("--soak-hours", type=float, default=DEFAULT_SOAK_HOURS)
    gates.add_argument("--max-per-day", type=int, default=DEFAULT_MAX_PER_DAY)
    gates.add_argument("--run-id", type=int)
    gates.set_defaults(run=cmd_gates)
    rolling = sub.add_parser("roll")
    rolling.add_argument("--sha", required=True)
    rolling.add_argument("--ring", choices=("production", "canary"), required=True)
    rolling.add_argument("--batch-size", type=int, default=2)
    rolling.add_argument("--health-budget", type=int, default=300)
    rolling.add_argument("--dry-run", action="store_true")
    rolling.set_defaults(run=cmd_roll)
    args = parser.parse_args(argv)
    if getattr(args, "batch_size", 1) < 1:
        parser.error("--batch-size must be at least 1")
    try:
        return args.run(args)
    except (Refused, ci_receipts.ReceiptError, RuntimeError, OSError, KeyError) as exc:
        print(f"promote: {type(exc).__name__}: {exc}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    sys.exit(main())
