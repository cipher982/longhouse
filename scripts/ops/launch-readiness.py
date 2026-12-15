#!/usr/bin/env python3
"""Verify that public launch surfaces all point at one exact Longhouse build.

`launch-readiness.py gates|record|run|funnel` is the launch gate table (scripts/ops/launch_gates.py); the build alignment
below is one of its gates."""

from __future__ import annotations

import argparse
import json
import os
import platform
import re
import subprocess
import sys
import tempfile
import time
import urllib.request
from dataclasses import dataclass
from dataclasses import replace
from pathlib import Path
from typing import Any
from typing import Callable

ACCEPTED_CONCLUSIONS = {"success"}
DEFAULT_REQUIRED_WORKFLOWS = (
    "CI",
    "Release",
    "Launch Gate",
    "Local Runtime Binary Release",
)


@dataclass(frozen=True)
class Check:
    name: str
    state: str
    detail: str
    hint: str | None = None
    # A workflow run for the exact SHA that main's supersede logic cancelled and no newer main run
    # covers yet: --redispatch-superseded may rerun it (gh run rerun keeps the exact SHA).
    rerun_id: str | None = None

    @property
    def ok(self) -> bool:
        return self.state == "succeeded"

    @property
    def terminal(self) -> bool:
        return self.state == "failed"


WORKFLOW_DISPATCH_FILES = {
    "CI": "contract-first-ci.yml",
    "Release": "release.yml",
    "Launch Gate": "launch-gate.yml",
    "Local Runtime Binary Release": "local-runtime-release.yml",
}


def repo_root() -> Path:
    return Path(__file__).resolve().parents[2]


def run(
    cmd: list[str],
    *,
    cwd: Path | None = None,
    check: bool = True,
    env: dict[str, str] | None = None,
) -> subprocess.CompletedProcess[str]:
    proc = subprocess.run(cmd, cwd=cwd, env=env, text=True, capture_output=True)
    if check and proc.returncode != 0:
        detail = (proc.stderr or proc.stdout).strip()
        raise RuntimeError(f"{' '.join(cmd)} failed: {detail}")
    return proc


def parse_args(argv: list[str] | None = None) -> argparse.Namespace:
    # The hosted canary ring, the same source deploy-status.sh reads. demo.longhouse.ai
    # redirects to the public demo (production ring), so it can never stand in for it.
    default_canary_subdomain = os.environ.get("HOSTED_CANARY_SUBDOMAIN") or "release-canary-a"
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sha", help="Target commit SHA. Defaults to git HEAD.")
    parser.add_argument("--repo", default="cipher982/longhouse", help="GitHub repo in OWNER/REPO form.")
    parser.add_argument(
        "--required-workflow",
        action="append",
        dest="required_workflows",
        help="Required exact-SHA workflow. May be repeated. Defaults to launch-critical workflows.",
    )
    parser.add_argument("--demo-url", default="https://longhouse.ai/api/health")
    parser.add_argument(
        "--canary-url",
        default=f"https://{default_canary_subdomain}.longhouse.ai/api/health",
    )
    parser.add_argument("--skip-workflows", action="store_true")
    parser.add_argument("--skip-live", action="store_true")
    parser.add_argument(
        "--skip-demo",
        action="store_true",
        help="Skip only the public demo live check; the canary live check still runs. "
        "The demo now moves on its own production ring (release-rings.md) and no "
        "longer has to match the release candidate.",
    )
    parser.add_argument("--skip-release", action="store_true")
    parser.add_argument("--release-tag", help="Check this release instead of the latest (a prerelease is not the latest).")
    parser.add_argument("--skip-public-package", action="store_true")
    parser.add_argument("--skip-runtime-artifacts", action="store_true")
    parser.add_argument("--wait", action="store_true", help="Poll until every check passes or timeout elapses.")
    parser.add_argument("--timeout", type=int, default=3600, help="Wait timeout in seconds. Default: 3600.")
    parser.add_argument("--poll", type=int, default=30, help="Wait poll interval in seconds. Default: 30.")
    parser.add_argument(
        "--discovery-grace",
        type=int,
        default=300,
        help="Seconds to allow required workflow runs to appear before missing evidence fails. Default: 300.",
    )
    parser.add_argument(
        "--accept-covering",
        action="store_true",
        help="Accept coverage, not only identity, on a busy main: a required workflow run on the SHA that a "
        "newer main push cancelled passes when the same workflow succeeded on a main commit descending from "
        "it, and the canary passes when it serves a descendant whose own Release succeeded. A "
        "genuine failure (anything but a superseded cancellation) stays terminal.",
    )
    parser.add_argument(
        "--redispatch-superseded",
        type=int,
        default=0,
        metavar="N",
        help="In --wait mode, rerun (exact SHA) a cancelled required run that nothing covers, at most N times "
        "per workflow, before treating the cancellation as terminal. Default: 0.",
    )
    parser.add_argument("--json", action="store_true", help="Emit machine-readable JSON.")
    return parser.parse_args(argv)


def resolve_sha(root: Path, rev: str | None) -> str:
    target = rev or "HEAD"
    return run(["git", "rev-parse", "--verify", f"{target}^{{commit}}"], cwd=root).stdout.strip()


def commit_matches(actual: str | None, expected: str) -> bool:
    actual = (actual or "").strip()
    expected = expected.strip()
    return bool(actual and expected and actual == expected)


def latest_run_by_workflow(runs: list[dict[str, Any]]) -> dict[str, dict[str, Any]]:
    latest: dict[str, dict[str, Any]] = {}
    for run_info in runs:
        workflow = str(run_info.get("workflowName") or "")
        if not workflow:
            continue
        current = latest.get(workflow)
        if current is None or int(run_info.get("databaseId") or 0) > int(current.get("databaseId") or 0):
            latest[workflow] = run_info
    return latest


RELEASE = "Release"
_FULL_SHA = re.compile(r"\b[0-9a-f]{40}\b")


def run_commit(item: dict[str, Any]) -> str:
    """The commit a run is about. A Release run starts from CI completing, so its own headSha can be main's
    head; its title is `Release <sha>`."""
    if item.get("workflowName") == RELEASE:
        found = _FULL_SHA.search(str(item.get("displayTitle") or ""))
        if found:
            return found.group(0)
    return str(item.get("headSha") or "")


def release_runs(repo: str, sha: str | None = None) -> list[dict[str, Any]]:
    """Main's recent Release runs, with headSha replaced by the commit each is about; only `sha`'s when given."""
    proc = run(
        ["gh", "run", "list", "-R", repo, "--workflow", RELEASE, "--branch", "main", "--limit", "50", "--json",
         "databaseId,workflowName,displayTitle,status,conclusion,headSha,url,event"],
        check=False,
    )
    try:
        runs = json.loads(proc.stdout or "[]") if proc.returncode == 0 else []
    except ValueError:
        runs = []
    runs = [{**item, "headSha": run_commit({**item, "workflowName": RELEASE})} for item in runs]
    return [item for item in runs if sha is None or item["headSha"] == sha]


def missing_workflow_hint(repo: str, sha: str, workflow: str) -> str:
    if workflow == RELEASE:
        return (
            "Release starts when CI completes green for the commit; if CI is still running or was superseded "
            f"there is none yet. To start one by hand: gh workflow run release.yml -R {repo} -f sha={sha}"
        )
    workflow_file = WORKFLOW_DISPATCH_FILES.get(workflow)
    if workflow_file is None:
        return (
            "No exact-SHA evidence exists for this required workflow. "
            "If it is path-filtered, dispatch it on a branch or tag that points at "
            f"{sha[:12]}."
        )
    return (
        "No exact-SHA evidence exists for this required workflow. "
        "It may be path-filtered for this commit; dispatch it on a branch or tag "
        f"that points at {sha[:12]}: "
        f"gh workflow run {workflow_file} -R {repo} --ref <branch-or-tag>"
    )


_FETCHED_FOR_ANCESTRY = False


def descends_from(ancestor: str, commit: str) -> bool:
    """`commit` contains `ancestor` (git merge-base --is-ancestor). A commit this checkout has not
    fetched yet triggers one `git fetch origin main`; still unknown reads as not descending."""
    global _FETCHED_FOR_ANCESTRY
    if not commit or commit == ancestor:
        return False
    for _ in range(2):
        proc = run(["git", "merge-base", "--is-ancestor", ancestor, commit], cwd=repo_root(), check=False)
        if proc.returncode in (0, 1):
            return proc.returncode == 0
        if _FETCHED_FOR_ANCESTRY:
            return False
        _FETCHED_FOR_ANCESTRY = True
        run(["git", "fetch", "--quiet", "origin", "main"], cwd=repo_root(), check=False)
    return False


def covering_run(repo: str, sha: str, workflow: str) -> Check | None:
    """The newest main run of `workflow` on a commit descending from `sha`: its success covers `sha`,
    one still running may, and None when no descendant run exists or all of them failed."""
    if workflow == RELEASE:
        runs = release_runs(repo)
    else:
        proc = run(
            [
                # Any main run, push or workflow_dispatch: Cut Release dispatches the path-filtered gates.
                "gh", "run", "list", "-R", repo, "--workflow", workflow, "--branch", "main",
                "--limit", "30", "--json", "databaseId,headSha,status,conclusion,url",
            ],
            check=False,
        )
        try:
            runs = json.loads(proc.stdout or "[]") if proc.returncode == 0 else []
        except ValueError:
            runs = []
    pending = None
    for item in runs:  # newest first
        head = str(item.get("headSha") or "")
        if not descends_from(sha, head):
            continue
        detail = f"covered by run {item.get('databaseId')} on descendant {head[:12]} {item.get('url')}"
        if item.get("status") == "completed" and item.get("conclusion") in ACCEPTED_CONCLUSIONS:
            return Check(f"workflow:{workflow}", "succeeded", detail)
        if item.get("status") != "completed" and pending is None:
            pending = Check(f"workflow:{workflow}", "pending", detail.replace("covered by", "awaiting covering"))
    return pending


def check_workflows(repo: str, sha: str, required: tuple[str, ...], accept_covering: bool = False) -> list[Check]:
    proc = run(
        [
            "gh",
            "run",
            "list",
            "-R",
            repo,
            "--commit",
            sha,
            "--limit",
            "100",
            "--json",
            "databaseId,workflowName,status,conclusion,headSha,url,event",
        ]
    )
    runs = [item for item in json.loads(proc.stdout or "[]") if item.get("headSha") == sha and item.get("workflowName") != RELEASE]
    if RELEASE in required:
        runs += release_runs(repo, sha)
    latest = latest_run_by_workflow(runs)

    checks: list[Check] = []
    for workflow in required:
        run_info = latest.get(workflow)
        if run_info is None:
            checks.append(
                Check(
                    f"workflow:{workflow}",
                    "missing",
                    "no exact-SHA run found",
                    hint=missing_workflow_hint(repo, sha, workflow),
                )
            )
            continue
        status = run_info.get("status")
        conclusion = run_info.get("conclusion")
        run_id = run_info.get("databaseId")
        url = run_info.get("url")
        ok = status == "completed" and conclusion in ACCEPTED_CONCLUSIONS
        terminal = status == "completed" and not ok
        detail = f"run {run_id} {status}/{conclusion or '-'} {url}"
        if accept_covering and workflow == RELEASE and status == "completed" and conclusion == "skipped":
            # Release starts when CI completes; when a newer push cancelled the candidate's CI, its
            # Release concludes skipped (v0.1.87, 2026-12-03). That is the same supersession: a
            # descendant's Release covers it, and until one does it waits, because a CI the
            # redispatch reruns starts a new Release for this commit. A real CI failure is terminal
            # on the CI check itself.
            covered = covering_run(repo, sha, workflow)
            waiting = Check(f"workflow:{workflow}", "pending", f"{detail}; skipped behind a superseded CI")
            checks.append(replace(covered, detail=f"run {run_id} skipped (superseded CI); {covered.detail}") if covered else waiting)
            continue
        if accept_covering and status == "completed" and conclusion == "cancelled":
            covered = covering_run(repo, sha, workflow)
            if covered is not None:
                checks.append(replace(covered, detail=f"run {run_id} cancelled (superseded); {covered.detail}"))
            else:
                checks.append(Check(f"workflow:{workflow}", "failed", f"{detail}; no newer main run covers it",
                                    rerun_id=str(run_id)))
            continue
        checks.append(
            Check(
                f"workflow:{workflow}",
                "succeeded" if ok else ("failed" if terminal else "pending"),
                detail,
            )
        )
    return checks


def fetch_json_url(url: str) -> dict[str, Any]:
    request = urllib.request.Request(url, headers={"User-Agent": "longhouse-launch-readiness"})
    with urllib.request.urlopen(request, timeout=15) as response:
        payload = json.loads(response.read().decode("utf-8"))
    if not isinstance(payload, dict):
        raise RuntimeError(f"{url} returned a non-object JSON payload")
    return payload


def release_passed(repo: str, commit: str) -> str | None:
    """The URL of `commit`'s own successful Release run, else None."""
    exact = release_runs(repo, commit)
    latest = max(exact, key=lambda r: int(r.get("databaseId") or 0), default=None)
    if latest and latest.get("status") == "completed" and latest.get("conclusion") in ACCEPTED_CONCLUSIONS:
        return str(latest.get("url"))
    return None


def runtime_changed(base: str, head: str) -> bool:
    """Whether base..head touches an input of the runtime image (release_plan.py, path-filters.yml runtime_image)."""
    sys.path.insert(0, str(Path(__file__).resolve().parent))
    import release_plan  # noqa: PLC0415 - only the covering canary check needs it

    return release_plan.runtime_changed(base, head)


def check_live_surface(name: str, url: str, sha: str, *, accept_covering: bool = False, repo: str | None = None) -> Check:
    try:
        payload = fetch_json_url(url)
    except Exception as exc:
        return Check(f"live:{name}", "pending", f"{url} unreachable: {exc}")
    build = payload.get("build")
    if not isinstance(build, dict):
        return Check(f"live:{name}", "pending", f"{url} response missing build object")
    commit = str(build.get("commit") or "")
    status = str(payload.get("status") or "")
    ok = commit_matches(commit, sha) and status in {"ok", "healthy", "degraded"}
    if not ok and accept_covering and repo and status in {"ok", "healthy", "degraded"} and descends_from(sha, commit):
        deploy = release_passed(repo, commit)
        if deploy:
            return Check(f"live:{name}", "succeeded", f"status={status} serves descendant {commit} of {sha[:12]}, "
                                                      f"whose Release passed ({deploy}) url={url}")
    if (not ok and accept_covering and repo and status in {"ok", "healthy", "degraded"} and descends_from(commit, sha)
            and not runtime_changed(commit, sha)):
        # A candidate whose range changes nothing the runtime image is built from is never deployed (its Release ends
        # after Plan), so the canary keeps serving an ancestor with the same runtime inputs (the first Cut Release
        # dry run, 2026-12-04). That ancestor already qualifies it once the candidate's own Release passed.
        own = release_passed(repo, sha)
        if own:
            return Check(f"live:{name}", "succeeded", f"status={status} serves ancestor {commit} of {sha[:12]} with the "
                                                      f"same runtime inputs; {sha[:12]}'s Release passed ({own}) url={url}")
    return Check(
        f"live:{name}",
        "succeeded" if ok else "pending",
        f"status={status or '<missing>'} commit={commit or '<missing>'} url={url}",
    )


def latest_release(repo: str, tag: str | None = None) -> tuple[str, str]:
    """The release to check and its commit: `tag`, or the latest. A release is a prerelease until Promote Machine
    Release moves `releases/latest`, so the release being cut names its tag."""
    tag = (tag or "").strip() or None
    if tag is None:
        release = run(["gh", "release", "view", "-R", repo, "--json", "tagName"])
        tag = json.loads(release.stdout)["tagName"]
    commit = run(["gh", "api", f"repos/{repo}/commits/{tag}", "--jq", ".sha"]).stdout.strip()
    return tag, commit


def check_latest_release(repo: str, sha: str, tag: str | None = None) -> tuple[Check, str | None]:
    try:
        tag, commit = latest_release(repo, tag)
    except Exception as exc:
        return Check("release:latest", "pending", f"could not resolve latest release: {exc}"), None
    ok = commit_matches(commit, sha)
    return Check("release:latest", "succeeded" if ok else "pending", f"{tag} commit={commit}"), tag


def check_public_package(tag: str, sha: str) -> Check:
    """The PyPI package is an archive/metadata companion now; verify the version exists."""
    del sha
    version = tag.removeprefix("v")
    url = f"https://pypi.org/pypi/longhouse/{version}/json"
    try:
        with urllib.request.urlopen(url, timeout=30) as response:
            payload = json.loads(response.read().decode("utf-8"))
    except Exception as exc:  # noqa: BLE001 - report the network/API reason as pending
        return Check("package:pypi", "pending", f"{url}: {exc}")
    actual_version = str((payload.get("info") or {}).get("version") or "")
    ok = actual_version == version
    return Check(
        "package:pypi",
        "succeeded" if ok else "pending",
        f"version={actual_version}",
    )


def runtime_artifact_components() -> tuple[str, ...]:
    components = ["engine", "runtime-host"]
    if platform.system() == "Darwin":
        components.append("desktop-app")
    return tuple(components)


def _download_release_asset(repo: str, tag: str, name: str, directory: Path) -> Path:
    directory.mkdir(parents=True, exist_ok=True)
    proc = run(
        ["gh", "release", "download", tag, "-R", repo, "--pattern", name, "--dir", str(directory), "--clobber"],
        cwd=directory,
        check=False,
    )
    target = directory / name
    if proc.returncode != 0 or not target.is_file():
        raise RuntimeError(f"could not download {name} from release {tag}: {(proc.stderr or proc.stdout).strip()}")
    return target


def _verify_release_asset_identity(repo: str, tag: str, sha: str, component: str) -> dict:
    version = tag.removeprefix("v")
    if component not in ("engine", "runtime-host", "desktop-app"):
        raise RuntimeError(f"unknown runtime artifact component {component}")
    system = platform.system()
    target = "darwin-arm64" if system == "Darwin" else "linux-x64"
    if component == "engine":
        asset_name = f"longhouse-engine-{target}"
    elif component == "runtime-host":
        asset_name = f"longhouse-runtime-{target}.tar.gz"
    else:
        asset_name = "Longhouse-macos-arm64.zip"
    with tempfile.TemporaryDirectory(prefix=f"longhouse-{component}-readiness-") as scratch:
        scratch_path = Path(scratch)
        asset = _download_release_asset(repo, tag, asset_name, scratch_path)
        if component == "engine":
            asset.chmod(0o755)
            identity = _engine_identity_from_binary(asset)
        elif component == "runtime-host":
            unpack = scratch_path / "runtime"
            unpack.mkdir()
            proc = run(["tar", "-xzf", str(asset), "-C", str(unpack)], cwd=scratch_path, check=False)
            if proc.returncode != 0:
                raise RuntimeError(f"could not unpack {asset_name}: {(proc.stderr or proc.stdout).strip()}")
            server = unpack / "longhouse-server"
            if not server.is_file():
                raise RuntimeError(f"{asset_name} contains no longhouse-server")
            server.chmod(0o755)
            identity = _engine_identity_from_binary(server)
        else:
            unpack = scratch_path / "app"
            unpack.mkdir()
            proc = run(["ditto", "-x", "-k", str(asset), str(unpack)], cwd=scratch_path, check=False)
            if proc.returncode != 0:
                raise RuntimeError(f"could not unpack {asset_name}: {(proc.stderr or proc.stdout).strip()}")
            apps = list(unpack.glob("*.app"))
            if not apps:
                raise RuntimeError(f"{asset_name} contains no app bundle")
            identity_path = apps[0] / "Contents" / "Resources" / "build-identity.json"
            identity = json.loads(identity_path.read_text(encoding="utf-8"))
        actual_commit = str(identity.get("commit") or "")
        actual_version = str(identity.get("version") or "")
        if actual_commit != sha or actual_version != version:
            raise RuntimeError(
                f"{component} identity mismatch: expected {sha} / {version}, "
                f"got {actual_commit} / {actual_version}"
            )
        return identity


def _engine_identity_from_binary(path: Path) -> dict:
    command = [str(path), "build-identity", "--json"]
    if path.name == "longhouse-server":
        command = [str(path), "version", "--json"]
    proc = run(command, cwd=path.parent, check=False)
    if proc.returncode != 0:
        raise RuntimeError(f"{path.name} identity command failed: {(proc.stderr or proc.stdout).strip()}")
    payload = json.loads(proc.stdout)
    if not isinstance(payload, dict):
        raise RuntimeError(f"{path.name} identity command emitted a non-object")
    build = payload.get("build")
    return build if isinstance(build, dict) else payload


def check_runtime_artifact(repo: str, tag: str, sha: str, component: str) -> Check:
    try:
        build = _verify_release_asset_identity(repo, tag, sha, component)
    except RuntimeError as exc:
        return Check(f"runtime-artifact:{component}", "pending", str(exc))
    version = tag.removeprefix("v")
    commit = str(build.get("commit") or "")
    actual_version = str(build.get("version") or "")
    ok = commit_matches(commit, sha) and actual_version == version
    return Check(
        f"runtime-artifact:{component}",
        "succeeded" if ok else "pending",
        f"version={actual_version} commit={commit}",
    )


def print_human(checks: list[Check]) -> None:
    for check in checks:
        prefix = "OK" if check.ok else "FAIL"
        print(f"{prefix} {check.name}: {check.detail}")
        if check.hint:
            print(f"  HINT {check.hint}")


def _cached_immutable_check(
    cache: dict[tuple[str, ...], Check],
    key: tuple[str, ...],
    build: Callable[[], Check],
) -> Check:
    cached = cache.get(key)
    if cached is not None:
        return cached
    check = build()
    if check.ok:
        cache[key] = check
    return check


def run_checks(
    args: argparse.Namespace,
    sha: str,
    required: tuple[str, ...],
    *,
    immutable_success_cache: dict[tuple[str, ...], Check] | None = None,
) -> list[Check]:
    cache = immutable_success_cache if immutable_success_cache is not None else {}
    checks: list[Check] = []
    if not args.skip_workflows:
        checks.extend(check_workflows(args.repo, sha, required, getattr(args, "accept_covering", False)))
    if not args.skip_live:
        if not args.skip_demo:
            checks.append(check_live_surface("demo", args.demo_url, sha))
        checks.append(check_live_surface("canary", args.canary_url, sha,
                                         accept_covering=getattr(args, "accept_covering", False), repo=args.repo))
    named_tag = (getattr(args, "release_tag", None) or "").strip() or None
    release_tag: str | None = named_tag
    if not args.skip_release:
        release_check, release_tag = check_latest_release(args.repo, sha, named_tag)
        checks.append(release_check)
    if not args.skip_public_package and release_tag:
        checks.append(
            _cached_immutable_check(
                cache,
                ("package:pypi", release_tag, sha),
                lambda: check_public_package(release_tag, sha),
            )
        )
    if not args.skip_runtime_artifacts and release_tag:
        for component in runtime_artifact_components():
            checks.append(
                _cached_immutable_check(
                    cache,
                    ("runtime-artifact", release_tag, sha, component),
                    lambda component=component: check_runtime_artifact(args.repo, release_tag, sha, component),
                )
            )
    return checks


def _expire_missing_workflows(checks: list[Check]) -> list[Check]:
    return [
        replace(
            check,
            state="failed",
            detail=f"{check.detail} after workflow discovery grace",
        )
        if check.state == "missing"
        else check
        for check in checks
    ]


RERUN_REGISTER_GRACE_S = 300  # GitHub may still report the old attempt as cancelled for a while after a rerun


def _redispatch_superseded(args: argparse.Namespace, sha: str, checks: list[Check], redispatched: dict[str, dict]) -> list[Check]:
    """Rerun each cancelled, uncovered exact-SHA run (bounded per workflow) and wait on it instead of failing.
    A rerun counts as in flight until the run is seen not cancelled, or RERUN_REGISTER_GRACE_S passes, so a
    lagging status cannot spend the whole budget back to back."""
    out = []
    for check in checks:
        state = redispatched.setdefault(check.name, {"count": 0, "at": None})
        if check.state != "failed" or not check.rerun_id:
            state["at"] = None  # the rerun registered (or was never needed)
            out.append(check)
            continue
        if state["at"] is not None and time.monotonic() - state["at"] < RERUN_REGISTER_GRACE_S:
            out.append(replace(check, state="pending", detail=f"{check.detail}; waiting for the rerun to register"))
            continue
        count = state["count"]
        if count >= args.redispatch_superseded:
            out.append(replace(check, detail=f"{check.detail}; re-dispatched {count} time(s) already"))
            continue
        proc = run(["gh", "run", "rerun", check.rerun_id, "-R", args.repo], check=False)
        state.update(count=count + 1, at=time.monotonic())
        if proc.returncode != 0:
            print(f"Re-dispatch of {check.name} run {check.rerun_id} for {sha[:12]} failed: {(proc.stderr or proc.stdout).strip()}",
                  file=sys.stderr)
            out.append(check)
            continue
        print(f"{check.name}: run {check.rerun_id} for {sha[:12]} was cancelled by a newer push and nothing newer covers it; "
              f"re-dispatched it for the exact SHA ({count + 1}/{args.redispatch_superseded})", file=sys.stderr)
        out.append(replace(check, state="pending", detail=f"{check.detail}; re-dispatched ({count + 1}/{args.redispatch_superseded})"))
    return out


MAX_FAILED_POLLS = 10  # consecutive failed polls in --wait mode before the error stands


def _pending_signature(checks: list[Check]) -> tuple[tuple[str, str, str], ...]:
    return tuple((check.name, check.state, check.detail) for check in checks if not check.ok)


def main(argv: list[str] | None = None) -> int:
    argv = sys.argv[1:] if argv is None else argv
    if argv and argv[0] in ("gates", "record", "run", "funnel"):
        # The launch gates (control-plane docs/specs/launch-readiness.md): every gate, read from its receipt.
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        import launch_gates  # noqa: PLC0415

        return launch_gates.main(argv)
    args = parse_args(argv)
    root = repo_root()
    sha = resolve_sha(root, args.sha)
    required = tuple(args.required_workflows or DEFAULT_REQUIRED_WORKFLOWS)

    started_at = time.monotonic()
    deadline = started_at + args.timeout
    attempt = 0
    last_pending_signature: tuple[tuple[str, str, str], ...] | None = None
    immutable_success_cache: dict[tuple[str, ...], Check] = {}
    redispatched: dict[str, dict] = {}
    failed_polls = 0
    while True:
        attempt += 1
        try:
            checks = run_checks(
                args,
                sha,
                required,
                immutable_success_cache=immutable_success_cache,
            )
        except RuntimeError as error:
            # One dropped connection to the GitHub API ended v0.1.87's release 7 min into
            # a 2 h wait (2026-12-03). In wait mode a failed poll is retried; only a run
            # of them (an outage or a bad token) or the deadline ends the wait.
            failed_polls += 1
            if not args.wait or failed_polls >= MAX_FAILED_POLLS or time.monotonic() >= deadline:
                raise
            print(f"Launch readiness poll {attempt} failed ({failed_polls}/{MAX_FAILED_POLLS}): {error}; retrying in {args.poll}s",
                  file=sys.stderr)
            time.sleep(args.poll)
            continue
        failed_polls = 0
        if args.wait and time.monotonic() - started_at >= args.discovery_grace:
            checks = _expire_missing_workflows(checks)
        if args.wait and args.redispatch_superseded:
            checks = _redispatch_superseded(args, sha, checks, redispatched)
        ok = all(check.ok for check in checks)
        terminal_failures = [check for check in checks if not check.ok and check.terminal]
        if ok or not args.wait or time.monotonic() >= deadline:
            break
        if terminal_failures:
            print(
                f"Launch readiness failed terminal checks for {sha[:12]}: {', '.join(check.name for check in terminal_failures)}",
                file=sys.stderr,
            )
            break
        pending_signature = _pending_signature(checks)
        if pending_signature != last_pending_signature:
            failing = ", ".join(f"{check.name}={check.state}" for check in checks if not check.ok) or "unknown"
            print(
                f"Launch readiness pending for {sha[:12]}: {failing}; retrying in {args.poll}s",
                file=sys.stderr,
            )
            last_pending_signature = pending_signature
        time.sleep(args.poll)

    if args.json:
        print(
            json.dumps(
                {
                    "target_sha": sha,
                    "ok": ok,
                    "attempts": attempt,
                    "checks": [{**check.__dict__, "ok": check.ok, "terminal": check.terminal} for check in checks],
                },
                indent=2,
            )
        )
    else:
        print(f"Launch readiness for {sha[:12]}")
        print_human(checks)
    return 0 if ok else 1


if __name__ == "__main__":
    sys.exit(main())
