#!/usr/bin/env python3
"""Steps of the Cut Release workflow (.github/workflows/cut-release.yml), and `make release`.

A CLI release (`longhouse` and `longhouse-engine` binaries, runtime daemons, and the notarized DMG) runs in
GitHub Actions from start to finish; nobody keeps a laptop open for it. RELEASE.md has the overview.

  cut_release.py plan [--version vX.Y.Z] [--sha SHA] [--nightly]
  cut_release.py launch-gate --sha SHA --ref BRANCH
  cut_release.py ci --sha SHA --ref BRANCH
  cut_release.py publish --version vX.Y.Z --sha SHA [--prev-tag vA.B.C] [--rerun-failed]
  cut_release.py verify --version vX.Y.Z
  cut_release.py finalize --version vX.Y.Z
  cut_release.py release-check --version vX.Y.Z [--rerun-failed] [--resume-only]
  cut_release.py record-version --version vX.Y.Z [--dry-run]
  cut_release.py dispatch [--version vX.Y.Z] [--sha SHA] [--dry-run] [--watch]     (make release)

A release is created as a draft. The publish runs attach every asset to the draft, the release's
signing job (local-runtime-release.yml, sign-checksums) signs the checksum manifest, `verify` checks the assets,
the signature and notarization, and only then does `finalize` publish it. Releases are immutable once published
(repository setting), so nothing attaches or replaces an asset afterwards. `finalize` also makes it the latest, so
the installer and every Machine Agent get it at once; the install, upgrade and compatibility checks run against the
live release. Without users, a bad release for as long as it takes to fix is cheaper than every release arriving late
(v0.1.110 waited 37 minutes on checks after it was published). A failed check fails the run, which reaches Sauron's
longhouse-ship-watch; RELEASE.md, "Rollback", points the installer back.

The version comes from the tag. Main's manifests are not bumped before a release: that bump commit
had to pass CI again on a busy main and failed releases on races (a superseded CI, a skipped
Release). Release builds stamp the tag's version into their own checkout
(scripts/build/stamp_release_version.py), and after a release ships, `record-version` pushes
"Record released version X" to main so development builds report it. That commit is pushed with the
workflow's token, which starts no workflow, so `plan` never picks it as a candidate.

Every step is safe to rerun: an existing tag at the same commit, an existing release and an
existing publish run are reused, never duplicated.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import subprocess
import sys
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path
from typing import Any, Callable

sys.path.insert(0, str(Path(__file__).resolve().parent))
from release_inputs import web_input  # noqa: E402

ROOT = Path(__file__).resolve().parents[2]
REPO = "cipher982/longhouse"
WORKFLOW = "cut-release.yml"
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
FULL_SHA = re.compile(r"\b[0-9a-f]{40}\b")
RECORD_SUBJECT = "Record released version "
BOT = "github-actions[bot] <41898282+github-actions[bot]@users.noreply.github.com>"
# The commit that taught release builds to take their version from the tag; older commits cannot be released here.
STAMP_SCRIPT = "scripts/build/stamp_release_version.py"
# What ships in a CLI release (the engine pair, runtime daemons and archive, the desktop app, the installer and its
# bundled web UI and configs). Python tooling under server/ is QA/dev only and does not ship. Only the automatic
# trigger reads this: a release by hand is always allowed.
RELEASE_INPUTS = (
    "engine/",
    ".cargo/config.toml", "runtime-host/.cargo/config.toml", "runtime-host/Cargo.toml", "runtime-host/Cargo.lock",
    "runtime-host/crates/",
    "desktop/", "config/models.json", "config/model-capabilities.json", "config/tool-tiers.json",
    "config/speed-slos.toml", "config/native_device_entrypoints.json", "config/longhouse-antigravity-hook.sh",
    "config/release-signing-public-key.pem", "schemas/transcript_shapes/", "scripts/install.sh",
)
# The native server now ships in each runtime archive.
NOT_RELEASE_INPUTS = ("engine/tests/", "engine/README.md")
# (workflow, timeout, dispatch inputs) for the runs that build a tag's assets onto the draft release.
PUBLISH_WORKFLOWS = (
    ("local-runtime-release.yml", 8 * 3600, ("tag_name={v}",)),
)
# Three checks of a published release each need a GitHub-hosted Mac, and GitHub has had none for over two hours
# (2026-12-15). Each job's own timeout stops a hung check, so this only bounds the wait for a machine.
MAC_WAIT = 6 * 3600
# Installs the published release on Linux and macOS. It runs only after
# the artifacts exist: started by the `release` event it gave up waiting while notarization ran (v0.1.87).
# Its Linux lanes already ran for the candidate commit before the tag.
RELEASE_CHECK = ("launch-gate.yml", MAC_WAIT, ("release_tag={v}", "run_ci_self_hosted=false"))
# Verify the published native installer and demo on Linux and macOS.
INSTALL_CHECK = ("verify-release-install.yml", MAC_WAIT, ("tag_name={v}",))
# The Machine Agent's own self-update from the previous stable release to this candidate, on fresh macOS and Linux
# runners (verify-machine-upgrade.yml).
UPGRADE_CHECK = ("verify-machine-upgrade.yml", MAC_WAIT, ("to_tag={v}",))
# This release's engine against the oldest server still serving users.
COMPAT_CHECK = ("verify-engine-compat.yml", 90 * 60, ("to_tag={v}",))
REQUIRED_ASSETS = (
    "longhouse-darwin-arm64",
    "longhouse-linux-x64",
    "longhouse-linux-arm64",
    "longhouse-engine-darwin-arm64",
    "longhouse-engine-linux-x64",
    "longhouse-engine-linux-arm64",
    "longhouse-catalogd-darwin-arm64",
    "longhouse-catalogd-linux-x64",
    "longhouse-catalogd-linux-arm64",
    "longhouse-searchd-darwin-arm64",
    "longhouse-searchd-linux-x64",
    "longhouse-searchd-linux-arm64",
    "longhouse-sqlite3-darwin-arm64",
    "longhouse-sqlite3-linux-x64",
    "longhouse-sqlite3-linux-arm64",
    "longhouse-runtime-darwin-arm64.tar.gz",
    "longhouse-runtime-linux-x64.tar.gz",
    "longhouse-runtime-linux-arm64.tar.gz",
    "Longhouse-macos-arm64.dmg",
    "local-runtime-macos-packaging.json",
    "local-runtime-checksums.txt",
    "local-runtime-checksums.txt.sig",
)
CHECKSUMS = "local-runtime-checksums.txt"
SIGNING_PUBLIC_KEY = ROOT / "config/release-signing-public-key.pem"
POLL_SECONDS = 60  # every personal token shares one 5000/h budget (zerg-ship: "Waiting on GitHub")


class Refused(Exception):
    """The request cannot be released as asked; the message says why."""


def run(cmd: list[str], *, cwd: Path = ROOT, check: bool = True, env: dict[str, str] | None = None) -> str:
    proc = subprocess.run(cmd, cwd=cwd, capture_output=True, text=True, env=env)
    if check and proc.returncode != 0:
        raise RuntimeError(f"{' '.join(cmd)} failed ({proc.returncode}): {(proc.stderr or proc.stdout).strip()}")
    return proc.stdout.strip()


def git(*args: str, cwd: Path = ROOT, check: bool = True) -> str:
    return run(["git", *args], cwd=cwd, check=check)


def gh(*args: str, check: bool = True) -> str:
    return run(["gh", *args], check=check)


def gh_retry(*args: str, attempts: int = 5) -> str:
    """A gh call that survives a dropped connection (one ended v0.1.87's release, 2026-12-03)."""
    for attempt in range(1, attempts + 1):
        try:
            return gh(*args)
        except RuntimeError as error:
            if attempt == attempts:
                raise
            print(f"gh {args[0]} {args[1] if len(args) > 1 else ''} failed ({attempt}/{attempts}): {error}; retrying",
                  file=sys.stderr)
            time.sleep(min(60, 5 * attempt))
    raise AssertionError("unreachable")


# --- plan --------------------------------------------------------------------------------------------------------


def version_key(tag: str) -> tuple[int, int, int]:
    match = STABLE_TAG.match(tag)
    if not match:
        raise Refused(f"{tag!r} is not a stable release version (vX.Y.Z)")
    return int(match[1]), int(match[2]), int(match[3])


def latest_tag(cwd: Path = ROOT) -> str | None:
    tags = [t for t in git("tag", "--list", "v*", cwd=cwd).splitlines() if STABLE_TAG.match(t)]
    return max(tags, key=version_key, default=None)


def next_patch(tag: str | None) -> str:
    if tag is None:
        return "v0.1.0"
    major, minor, patch = version_key(tag)
    return f"v{major}.{minor}.{patch + 1}"


def is_release_input(path: str) -> bool:
    return web_input(path) or (not path.startswith(NOT_RELEASE_INPUTS) and any(
        path.startswith(item) if item.endswith("/") else path == item for item in RELEASE_INPUTS
    ))


def is_refresh_input(path: str) -> bool:
    """What a development machine builds: its agent, CLI and Mac app. A new app icon waits for the next of these."""
    return is_release_input(path) and path.startswith(("engine/", "desktop/", "config/", "schemas/", ".cargo/"))


def candidate_head(commit: str, cwd: Path = ROOT) -> str:
    """`commit`, or the newest commit under it that is not a "Record released version" commit. Those are pushed by
    the workflow's token, which starts no CI, so no gate could ever pass on one; they change only version strings."""
    while git("log", "-1", "--format=%s", commit, cwd=cwd).startswith(RECORD_SUBJECT):
        commit = git("rev-parse", f"{commit}^", cwd=cwd)
    return commit


def shipped_changes(prev_commit: str, sha: str, cwd: Path = ROOT) -> list[str]:
    """Release inputs changed in prev_commit..sha, not counting "Record released version" commits: they touch the
    manifests (release inputs) after every release and would otherwise make every later push look releasable."""
    log = git("log", "--format=%x00%s", "--no-renames", "--diff-merges=first-parent", "--name-only", f"{prev_commit}..{sha}", cwd=cwd)
    paths: set[str] = set()
    for entry in log.split("\x00")[1:]:
        subject, _, names = entry.partition("\n")
        if not subject.startswith(RECORD_SUBJECT):
            paths.update(name for name in names.splitlines() if is_release_input(name))
    return sorted(paths)


def tags_at(sha: str, cwd: Path = ROOT) -> list[str]:
    return [t for t in git("tag", "--points-at", sha, cwd=cwd).splitlines() if STABLE_TAG.match(t)]


def is_ancestor(ancestor: str, commit: str, cwd: Path = ROOT) -> bool:
    return subprocess.run(["git", "merge-base", "--is-ancestor", ancestor, commit], cwd=cwd).returncode == 0


def plan(
    *,
    version: str = "",
    sha: str = "",
    nightly: bool = False,
    cwd: Path = ROOT,
) -> dict[str, str]:
    """Decide what to release. `go` is "false" with a `reason` when the automatic trigger has nothing to do;
    a request that cannot be honoured raises Refused."""
    out = {"go": "false", "version": "", "sha": "", "prev_tag": "", "resume": "false", "reason": ""}
    main = git("rev-parse", "origin/main", cwd=cwd)
    prev = latest_tag(cwd)
    out["prev_tag"] = prev or ""
    # The nightly run releases main's head when something that ships changed since the last tag; nobody waits on
    # it. A release by hand is always allowed.
    auto = nightly
    sha_given = bool(sha)

    if auto:
        sha = candidate_head(main, cwd)
    elif sha:
        sha = git("rev-parse", "--verify", f"{sha}^{{commit}}", cwd=cwd)
    else:
        sha = candidate_head(main, cwd)
    if not is_ancestor(sha, main, cwd):
        raise Refused(f"{sha[:12]} is not on origin/main")

    if version:
        version = version if version.startswith("v") else f"v{version}"
        version_key(version)
        existing = git("rev-parse", "--verify", "--quiet", f"refs/tags/{version}^{{commit}}", cwd=cwd, check=False)
        if existing:
            # A tag an earlier attempt created: finish that release, never move the tag.
            if sha_given and sha != existing:
                raise Refused(f"{version} already exists at {existing[:12]}, not {sha[:12]}; tags never move")
            out.update(go="true", version=version, sha=existing, resume="true",
                       reason=f"{version} exists at {existing[:12]}; finishing that release")
            return out
        if prev and version_key(version) <= version_key(prev):
            raise Refused(f"{version} is not newer than the latest release {prev}")
    else:
        version = next_patch(prev)

    tagged = tags_at(sha, cwd)
    if tagged:
        message = f"{sha[:12]} is already released as {', '.join(tagged)}; a commit is released once"
        if auto:
            out["reason"] = message
            return out
        raise Refused(message)
    if prev:
        prev_commit = git("rev-parse", f"{prev}^{{commit}}", cwd=cwd)
        if sha == prev_commit or not is_ancestor(prev_commit, sha, cwd):
            message = f"{sha[:12]} adds nothing to {prev} ({prev_commit[:12]})"
            if auto:
                out["reason"] = message
                return out
            raise Refused(message)
        if auto:
            shipped = shipped_changes(prev_commit, sha, cwd)
            if not shipped:
                out["reason"] = f"nothing that ships in a CLI release changed since {prev}"
                return out
    if subprocess.run(["git", "cat-file", "-e", f"{sha}:{STAMP_SCRIPT}"], cwd=cwd).returncode != 0:
        raise Refused(f"{sha[:12]} predates {STAMP_SCRIPT}; its release builds would not take the tag's version")

    out.update(go="true", version=version, sha=sha, reason=f"release {version} at {sha[:12]} (after {prev or 'nothing'})")
    return out


def write_outputs(values: dict[str, str]) -> None:
    lines = "".join(f"{key}={value}\n" for key, value in values.items())
    target = os.environ.get("GITHUB_OUTPUT")
    if target:
        with open(target, "a", encoding="utf-8") as handle:
            handle.write(lines)
    print(json.dumps(values, indent=2))


# --- launch gate ---------------------------------------------------------------------------------------------------


def launch_gate(sha: str, ref: str) -> None:
    """Launch Gate is path-filtered on push, so a candidate often has no run of its own. Dispatch one on `ref` (a
    branch at exactly `sha`) when none exists; launch-readiness then waits for it like any other gate."""
    runs = json.loads(gh_retry("run", "list", "-R", REPO, "--workflow", "launch-gate.yml", "--commit", sha,
                               "--limit", "5", "--json", "databaseId,status,conclusion"))
    if runs:
        print(f"Launch Gate already ran for {sha[:12]}: run {runs[0]['databaseId']} {runs[0]['status']}/{runs[0].get('conclusion') or '-'}")
        return
    gh_retry("workflow", "run", "launch-gate.yml", "-R", REPO, "--ref", ref)
    print(f"Dispatched Launch Gate on {ref} ({sha[:12]})")


CI_DISPATCH_LIST_TIMEOUT = 300
CI_DISPATCH_LIST_POLL = 10
MAIN_CI_WAIT = 900  # A main CI run takes about 4 minutes; one still going after this is stuck, so dispatch anyway.
MAIN_CI_POLL = 45


def candidate_ci(sha: str, ref: str) -> None:
    """Give the candidate a CI run no main push can cancel.

    Main's CI runs share one concurrency group, so with several agents pushing, a newer push replaces nearly every
    queued run and almost no commit gets a green CI of its own; v0.1.96 waited about two hours for one
    (2026-12-08). A run dispatched on `ref` (a branch at exactly `sha`) gets a per-SHA group instead, and
    launch-readiness reads the newest exact-SHA run. A finished green run, or a run already going on `ref`, is
    enough; anything else gets a dispatched run.

    A main run still going is waited for, and is enough if it passes: every cut from a fresh push used to run the
    whole suite twice at once, with the same verdict each time. It is not taken on trust, because with a failed job
    it cancels itself for a newer push (scripts/ci/yield_failed_main_run.py); then the candidate gets its own run.
    """
    def ci_runs() -> list[dict[str, Any]]:
        return json.loads(gh_retry("run", "list", "-R", REPO, "--workflow", "contract-first-ci.yml", "--commit", sha,
                                   "--limit", "10", "--json", "databaseId,status,conclusion,headBranch"))

    give_up = time.monotonic() + MAIN_CI_WAIT
    following = None  # By id: a started run can read "queued" again while its jobs wait for runners.
    while True:
        runs = ci_runs()
        for item in runs:
            if item.get("conclusion") == "success" or (item.get("status") == "in_progress" and item.get("headBranch") == ref):
                print(f"CI already covers {sha[:12]} on its own: run {item['databaseId']} {item['status']}/{item.get('conclusion') or '-'}")
                return
        going = next((item for item in runs if item.get("status") != "completed" and (
            item["databaseId"] == following or (item.get("status") == "in_progress" and item.get("headBranch") == "main"))), None)
        if going is None or time.monotonic() >= give_up:
            break
        if following is None:
            print(f"Waiting for main's own CI run {going['databaseId']} on {sha[:12]}", flush=True)
        following = going["databaseId"]
        time.sleep(MAIN_CI_POLL)
    newest_before = max((int(item.get("databaseId") or 0) for item in runs), default=0)
    gh_retry("workflow", "run", "contract-first-ci.yml", "-R", REPO, "--ref", ref)
    # `gh workflow run` returns before the run is listed, and launch-readiness reads the newest exact-SHA run, so
    # until the dispatched run shows up an older failed run is the newest and fails the wait at once (v0.1.96
    # attempt 2, 2026-12-08). Return only once the new run is listed.
    deadline = time.monotonic() + CI_DISPATCH_LIST_TIMEOUT
    while True:
        fresh = [item for item in ci_runs() if int(item.get("databaseId") or 0) > newest_before]
        if fresh:
            print(f"Dispatched CI on {ref} ({sha[:12]}): run {fresh[0]['databaseId']}; a newer main push cannot cancel it")
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(f"CI dispatched on {ref} ({sha[:12]}) but no new run was listed after "
                               f"{CI_DISPATCH_LIST_TIMEOUT}s")
        time.sleep(CI_DISPATCH_LIST_POLL)


# --- publish -------------------------------------------------------------------------------------------------------


# Repairs to the smoke tests must also apply when resuming an immutable release.
# The verifier runs on main, installs the exact tag and checks its build identity.
# Publishing and Launch Gate still run on the tag.
VERIFIERS = {INSTALL_CHECK[0]: "Verify Release Install", UPGRADE_CHECK[0]: "Verify Machine Upgrade",
             COMPAT_CHECK[0]: "Verify Engine Compatibility"}


def tag_runs(workflow: str, version: str) -> list[dict[str, Any]]:
    """Runs for this exact release, newest first."""
    if workflow in VERIFIERS:
        title = f"{VERIFIERS[workflow]} {version}"
        runs = json.loads(gh_retry("run", "list", "-R", REPO, "--workflow", workflow, "--branch", "main",
                                   "--event", "workflow_dispatch", "--limit", "50",
                                   "--json", "displayTitle,databaseId,status,conclusion,url,attempt"))
        return [run for run in runs if run["displayTitle"] == title]
    return json.loads(gh_retry("run", "list", "-R", REPO, "--workflow", workflow, "--branch", version, "--limit", "10",
                               "--json", "databaseId,status,conclusion,event,url,attempt,createdAt"))


def ensure_release(version: str, sha: str, prev_tag: str, run_url: str) -> None:
    if git("ls-remote", "--tags", "origin", f"refs/tags/{version}"):
        git("fetch", "--quiet", "--force", "origin", f"refs/tags/{version}:refs/tags/{version}")
        tagged = git("rev-parse", f"{version}^{{commit}}")
        if tagged != sha:
            raise Refused(f"{version} already exists at {tagged[:12]}, not {sha[:12]}; tags never move")
        print(f"Tag {version} exists at {sha[:12]}; reusing it")
    else:
        git("push", "origin", f"{sha}:refs/tags/{version}")
        print(f"Tagged {sha[:12]} as {version}")
    if gh("release", "view", version, "-R", REPO, "--json", "tagName", check=False):
        print(f"Release {version} exists; reusing it")
        return
    notes = f"Cut by {run_url}"
    if prev_tag:
        notes = f"**Full Changelog**: https://github.com/{REPO}/compare/{prev_tag}...{version}\n\n{notes}"
    # A draft until `finalize`: nobody can download it, and every asset is attached before it becomes immutable.
    gh_retry("release", "create", version, "-R", REPO, "--verify-tag", "--draft", "--title", version, "--notes", notes)
    print(f"Created draft release {version}")


def runner_shortage(run_id: int, attempt: int) -> bool:
    """Retry only when every unsuccessful job was explicitly refused a hosted runner."""
    repo = f"repos/{REPO}"
    jobs = json.loads(gh_retry("api", f"{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100"))
    if len(jobs["jobs"]) != jobs["total_count"]:
        return False
    failed = [j for j in jobs["jobs"] if j["conclusion"] not in ("success", "skipped", "neutral")]
    for job in failed:
        if job["conclusion"] not in ("cancelled", "failure") or job.get("runner_name") or job.get("steps"):
            return False
        notes = json.loads(gh_retry("api", f"{repo}/check-runs/{job['id']}/annotations"))
        if not any("job was not acquired by Runner of type hosted" in n["message"] for n in notes):
            return False
    return bool(failed)


def wait_for_run(
    workflow: str,
    version: str,
    timeout: int,
    fields: tuple[str, ...],
    *,
    rerun_failed: bool,
    poll: int = POLL_SECONDS,
    runs_for: Callable[[str, str], list[dict[str, Any]]] = tag_runs,
    clock: Callable[[], float] = time.monotonic,
    sleep: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    """Wait for `workflow`'s run for the tag, dispatching it once when none exists. A release made with the
    workflow's own token fires no `release` event, so the dispatch is the normal path, not a fallback. With
    `rerun_failed` (a rerun of Cut Release) a failed run is rerun once instead of failing again. Jobs GitHub found no
    machine for are rerun until `timeout`: they say nothing about the release."""
    deadline = clock() + timeout
    dispatched = False
    retried: tuple[int, int] | None = None
    last = ""
    while True:
        runs = runs_for(workflow, version)
        newest = runs[0] if runs else None
        if newest is None and not dispatched:
            inputs = [arg for field in fields for arg in ("-f", field.format(v=version))]
            ref = "main" if workflow in VERIFIERS else version
            gh_retry("workflow", "run", workflow, "-R", REPO, "--ref", ref, *inputs)
            dispatched = True
            print(f"{workflow}: dispatched for {version}")
        elif newest is not None and newest["status"] == "completed":
            if newest.get("conclusion") == "success":
                print(f"{workflow}: run {newest['databaseId']} succeeded {newest['url']}")
                return newest
            run_id, attempt = newest["databaseId"], newest.get("attempt", 1)
            # The API can still show the previous completed attempt just after a rerun.
            if (run_id, attempt) == retried:
                pass
            elif (rerun_failed and retried is None) or (
                workflow in (RELEASE_CHECK[0], INSTALL_CHECK[0], UPGRADE_CHECK[0], "local-runtime-release.yml")
                and clock() < deadline and runner_shortage(run_id, attempt)
            ):
                gh_retry("run", "rerun", str(run_id), "-R", REPO, "--failed")
                retried = (run_id, attempt)
                print(f"{workflow}: reran failed jobs of {newest['url']} after attempt {attempt}")
            else:
                raise Refused(f"{workflow} run {newest['databaseId']} for {version} concluded {newest.get('conclusion')}: "
                              f"{newest['url']} (read it with gh run view {newest['databaseId']} --log-failed)")
        elif newest is not None:
            state = f"{workflow}: run {newest['databaseId']} {newest['status']} {newest['url']}"
            if state != last:
                print(state)
                last = state
        if clock() >= deadline:
            raise Refused(f"{workflow} for {version} did not finish within {timeout // 60} min")
        sleep(poll)


def publish(version: str, sha: str, prev_tag: str, *, rerun_failed: bool) -> None:
    run_url = f"{os.environ.get('GITHUB_SERVER_URL', 'https://github.com')}/{REPO}/actions/runs/{os.environ.get('GITHUB_RUN_ID', 'local')}"
    ensure_release(version, sha, prev_tag, run_url)
    for workflow, timeout, fields in PUBLISH_WORKFLOWS:
        wait_for_run(workflow, version, timeout, fields, rerun_failed=rerun_failed)


def release_check(version: str, *, rerun_failed: bool, resume_only: bool = False) -> None:
    # A tag's install run can be the newest Launch Gate at this SHA. Recover it before
    # readiness sees a failed attempt. A tag alone does not mean any assets are public.
    if resume_only:
        if not tag_runs(RELEASE_CHECK[0], version):
            return
        release = json.loads(gh_retry("release", "view", version, "-R", REPO, "--json", "isDraft"))
        if release["isDraft"]:
            return
    checks = (RELEASE_CHECK, INSTALL_CHECK, UPGRADE_CHECK, COMPAT_CHECK)
    with ThreadPoolExecutor(max_workers=len(checks)) as pool:
        runs = [pool.submit(wait_for_run, workflow, version, timeout, fields, rerun_failed=rerun_failed)
                for workflow, timeout, fields in checks]
    problems = [str(error) for error in (run.exception() for run in runs) if error]
    if problems:
        raise Refused(f"{version} is live and failed its checks:\n  " + "\n  ".join(problems))


# --- verify --------------------------------------------------------------------------------------------------------


def missing_assets(version: str, assets: list[str]) -> list[str]:
    bare = version.removeprefix("v")
    return [name.format(v=bare) for name in REQUIRED_ASSETS if name.format(v=bare) not in assets]


def notarization_problems(manifest: dict[str, Any]) -> list[str]:
    return [
        f"{field}={manifest.get(field)!r}"
        for field in ("notarization_status", "public_download_notarization_status")
        if manifest.get(field) != "notarized"
    ]


def verify(version: str) -> None:
    assets = json.loads(gh_retry("release", "view", version, "-R", REPO, "--json", "assets"))["assets"]
    names = sorted(asset["name"] for asset in assets)
    print("\n".join(names))
    missing = missing_assets(version, names)
    if missing:
        raise Refused(f"release {version} is missing {', '.join(missing)}")
    with tempfile.TemporaryDirectory(prefix="cut-release-verify-") as scratch:
        gh_retry("release", "download", version, "-R", REPO, "--pattern", "local-runtime-macos-packaging.json", "--dir", scratch)
        manifest = json.loads((Path(scratch) / "local-runtime-macos-packaging.json").read_text(encoding="utf-8"))
        signature_problem = checksums_signature_problem(Path(scratch), version)
    problems = notarization_problems(manifest)
    if problems:
        raise Refused(f"release {version} is not notarized: {', '.join(problems)}")
    if signature_problem:
        raise Refused(signature_problem)
    print(f"{version}: every asset present; the checksums carry the release signature; the app and the DMG are notarized")


def checksums_signature_problem(scratch: Path, version: str, public_key: Path = SIGNING_PUBLIC_KEY) -> str:
    """Why the release's checksum manifest does not verify against the pinned release key, or ""."""
    for name in (CHECKSUMS, f"{CHECKSUMS}.sig"):
        gh_retry("release", "download", version, "-R", REPO, "--pattern", name, "--dir", str(scratch), "--clobber")
    # The release key signs "longhouse release <tag>" and then the manifest (sign-checksums), binding it to this tag.
    signed = scratch / f"{CHECKSUMS}.signed"
    signed.write_bytes(f"longhouse release {version}\n".encode() + (scratch / CHECKSUMS).read_bytes())
    checked = subprocess.run(
        ["openssl", "dgst", "-sha256", "-verify", str(public_key), "-signature", str(scratch / f"{CHECKSUMS}.sig"),
         str(signed)],
        capture_output=True, text=True,
    )
    if checked.returncode != 0:
        return f"release {version}: {CHECKSUMS} is not signed by the release key ({(checked.stdout + checked.stderr).strip()})"
    return ""


# --- finalize ------------------------------------------------------------------------------------------------------


def finalize(version: str) -> None:
    """Publish the verified draft and make it the latest, which the installer and every Machine Agent follow. With
    immutable releases on, its assets and tag are fixed from here."""
    release = json.loads(gh_retry("release", "view", version, "-R", REPO, "--json", "isDraft,url"))
    if not release["isDraft"]:
        # Already published: a rerun must not take `latest` back from a newer release or from a rollback.
        print(f"{release['url']} is already published")
        return
    latest = json.loads(gh_retry("api", f"repos/{REPO}/releases/latest"))["tag_name"]
    newest = version_key(version) > version_key(latest)
    gh_retry("release", "edit", version, "-R", REPO, "--draft=false", "--prerelease=false",
             "--latest" if newest else "--latest=false")
    published = json.loads(gh_retry("api", f"repos/{REPO}/releases/tags/{version}"))
    if published["draft"]:
        raise Refused(f"{version} is still a draft after publishing it")
    print(f"Published {release['url']} ({'now the latest' if newest else f'{latest} stays the latest'}, "
          f"immutable={published.get('immutable')})")


# --- record-version ------------------------------------------------------------------------------------------------


def main_declared_version(tree: Path) -> str:
    """The version main's server/pyproject.toml declares (every manifest carries the same one)."""
    match = re.search(r'(?m)^version = "([^"\n]*)"', (tree / "server" / "pyproject.toml").read_text(encoding="utf-8"))
    if match is None:
        raise Refused(f"{tree / 'server' / 'pyproject.toml'} declares no version")
    return match.group(1)


def record_version(version: str, *, dry_run: bool, attempts: int = 5, cwd: Path = ROOT) -> str:
    """Write `version` into main's manifests and push it, replaying on a fresh main when another push wins the race.
    Returns the pushed commit, or "" when main already declares the version or a newer one (or in a dry run)."""
    bare = version.removeprefix("v")
    with tempfile.TemporaryDirectory(prefix="cut-release-record-") as scratch:
        tree = Path(scratch) / "main"
        try:
            for attempt in range(1, attempts + 1):
                git("fetch", "--quiet", "origin", "main", cwd=cwd)
                if tree.exists():
                    git("worktree", "remove", "--force", str(tree), cwd=cwd)
                git("worktree", "add", "--quiet", "--detach", str(tree), "origin/main", cwd=cwd)
                declared = main_declared_version(tree)
                if version_key(f"v{declared}") > version_key(version):
                    # A rerun of a superseded release (v0.1.101 after v0.1.102 shipped, 2026-12-11) must not walk
                    # main's manifests back.
                    print(f"main already declares {declared}, newer than {bare}; not recording {bare}")
                    return ""
                changed = run([sys.executable, str(tree / STAMP_SCRIPT), version, "--root", str(tree)], cwd=tree)
                if not changed:
                    print(f"main already declares {bare}")
                    return ""
                print(changed)
                if dry_run:
                    print(git("diff", "--stat", cwd=tree))
                    print(f"dry run: would push {RECORD_SUBJECT}{bare} onto {git('rev-parse', 'HEAD', cwd=tree)[:12]}")
                    return ""
                name, email = BOT[: BOT.index(" <")], BOT[BOT.index("<") + 1 : -1]
                git("-c", f"user.name={name}", "-c", f"user.email={email}", "commit", "--quiet", "-a",
                    "-m", f"{RECORD_SUBJECT}{bare}", "-m",
                    f"{version} shipped. Release builds take their version from the tag; this keeps development "
                    "builds, the hosted runtime and the iOS app on the released version.", cwd=tree)
                pushed = subprocess.run(["git", "push", "--quiet", "origin", "HEAD:refs/heads/main"], cwd=tree,
                                        capture_output=True, text=True)
                if pushed.returncode == 0:
                    commit = git("rev-parse", "HEAD", cwd=tree)
                    print(f"Pushed {RECORD_SUBJECT}{bare}: {commit}")
                    return commit
                print(f"push lost a race ({attempt}/{attempts}): {pushed.stderr.strip()}; replaying on the new main",
                      file=sys.stderr)
                time.sleep(5 * attempt)
            raise Refused(f"could not push {RECORD_SUBJECT}{bare} after {attempts} attempts")
        finally:
            if tree.exists():
                git("worktree", "remove", "--force", str(tree), cwd=cwd, check=False)


# --- dispatch (make release) ---------------------------------------------------------------------------------------


def dispatch(version: str, sha: str, dry_run: bool, watch: bool) -> int:
    started = time.time()
    args = ["workflow", "run", WORKFLOW, "-R", REPO, "--ref", "main", "-f", f"dry_run={'true' if dry_run else 'false'}"]
    if version:
        args += ["-f", f"version={version}"]
    if sha:
        args += ["-f", f"sha={sha}"]
    gh(*args)
    run_info = None
    for _ in range(12):
        time.sleep(5)
        runs = json.loads(gh("run", "list", "-R", REPO, "--workflow", WORKFLOW, "--event", "workflow_dispatch",
                             "--limit", "5", "--json", "databaseId,url,createdAt,status"))
        fresh = [r for r in runs if _epoch(r["createdAt"]) >= started - 30]
        if fresh:
            run_info = fresh[0]
            break
    if run_info is None:
        print(f"Dispatched {WORKFLOW}; find the run at https://github.com/{REPO}/actions/workflows/{WORKFLOW}")
        return 0 if not watch else 1
    print(f"Cut Release: {run_info['url']}")
    if not watch:
        print("It runs unattended; Sauron's ship watch hands a failure to the release fixer. Follow it with "
              "`make release-watch RUN=" + str(run_info["databaseId"]) + "`.")
        return 0
    return watch_run(str(run_info["databaseId"]))


def _epoch(stamp: str) -> float:
    from datetime import datetime

    return datetime.fromisoformat(stamp.replace("Z", "+00:00")).timestamp()


def watch_run(run_id: str) -> int:
    """Follow a Cut Release run once a minute (not `gh run watch`: it polls every 3 s and the token budget is
    shared) and print each step as it changes."""
    seen: dict[str, str] = {}
    while True:
        try:
            view = json.loads(gh("run", "view", run_id, "-R", REPO, "--json", "status,conclusion,url,jobs"))
        except RuntimeError as error:
            print(f"(could not read run {run_id}: {error}; retrying)", file=sys.stderr)
            time.sleep(POLL_SECONDS)
            continue
        for job in view.get("jobs") or []:
            for step in job.get("steps") or []:
                key = f"{job['name']} / {step['name']}"
                state = step.get("conclusion") or step.get("status") or ""
                if seen.get(key) != state and state not in ("pending", "queued"):
                    seen[key] = state
                    print(f"{time.strftime('%H:%M:%S')} {key}: {state}")
        if view["status"] == "completed":
            print(f"Cut Release {view['conclusion']}: {view['url']}")
            return 0 if view["conclusion"] == "success" else 1
        time.sleep(POLL_SECONDS)


# --- cli -----------------------------------------------------------------------------------------------------------


def main(argv: list[str] | None = None) -> int:
    sys.stdout.reconfigure(line_buffering=True)  # progress reaches a log or a CI step as it happens
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)
    p = sub.add_parser("plan")
    p.add_argument("--version", default="")
    p.add_argument("--sha", default="")
    p.add_argument("--nightly", action="store_true", help="the scheduled run: release main's head if anything ships")
    p = sub.add_parser("launch-gate")
    p.add_argument("--sha", required=True)
    p.add_argument("--ref", required=True)
    p = sub.add_parser("ci")
    p.add_argument("--sha", required=True)
    p.add_argument("--ref", required=True)
    p = sub.add_parser("publish")
    p.add_argument("--version", required=True)
    p.add_argument("--sha", required=True)
    p.add_argument("--prev-tag", default="")
    p.add_argument("--rerun-failed", action="store_true")
    p = sub.add_parser("release-check")
    p.add_argument("--resume-only", action="store_true")
    p.add_argument("--version", required=True)
    p.add_argument("--rerun-failed", action="store_true")
    p = sub.add_parser("verify")
    p.add_argument("--version", required=True)
    p = sub.add_parser("finalize")
    p.add_argument("--version", required=True)
    p = sub.add_parser("record-version")
    p.add_argument("--version", required=True)
    p.add_argument("--dry-run", action="store_true")
    p = sub.add_parser("dispatch")
    p.add_argument("--version", default="")
    p.add_argument("--sha", default="")
    p.add_argument("--dry-run", action="store_true")
    p.add_argument("--watch", action="store_true")
    p = sub.add_parser("watch")
    p.add_argument("run_id")
    args = parser.parse_args(argv)
    try:
        if args.command == "plan":
            write_outputs(plan(version=args.version.strip(), sha=args.sha.strip(),
                               nightly=args.nightly))
        elif args.command == "launch-gate":
            launch_gate(args.sha, args.ref)
        elif args.command == "ci":
            candidate_ci(args.sha, args.ref)
        elif args.command == "publish":
            publish(args.version, args.sha, args.prev_tag, rerun_failed=args.rerun_failed)
        elif args.command == "release-check":
            release_check(args.version, rerun_failed=args.rerun_failed, resume_only=args.resume_only)
        elif args.command == "verify":
            verify(args.version)
        elif args.command == "finalize":
            finalize(args.version)
        elif args.command == "record-version":
            record_version(args.version, dry_run=args.dry_run)
        elif args.command == "dispatch":
            return dispatch(args.version.strip(), args.sha.strip(), args.dry_run, args.watch)
        elif args.command == "watch":
            return watch_run(args.run_id)
    except Refused as refused:
        print(f"cut_release: {refused}", file=sys.stderr)
        return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
