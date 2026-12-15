#!/usr/bin/env python3
"""Contracts for the CLI release (scripts/ops/cut_release.py, .github/workflows/cut-release.yml).

Runs against fixture git repositories and fake GitHub answers; nothing here talks to GitHub.
"""

from __future__ import annotations

import importlib.util
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
_SPEC = importlib.util.spec_from_file_location("cut_release", ROOT / "scripts" / "ops" / "cut_release.py")
assert _SPEC is not None and _SPEC.loader is not None
cr = importlib.util.module_from_spec(_SPEC)
sys.modules["cut_release"] = cr
_SPEC.loader.exec_module(cr)

WORKFLOW = (ROOT / ".github" / "workflows" / "cut-release.yml").read_text(encoding="utf-8")
MANIFESTS = {
    "server/pyproject.toml": '[project]\nname = "longhouse"\nversion = "{v}"\n',
    "server/uv.lock": '[[package]]\nname = "longhouse"\nversion = "{v}"\n',
    "engine/Cargo.toml": '[package]\nname = "longhouse-engine"\nversion = "{v}"\n',
    "engine/Cargo.lock": '[[package]]\nname = "longhouse-engine"\nversion = "{v}"\n',
    "ios/XcodeHarness/Configs/Version.xcconfig": "MARKETING_VERSION = {v}\n",
}


def sh(cwd: Path, *args: str) -> str:
    return subprocess.run(args, cwd=cwd, check=True, capture_output=True, text=True).stdout.strip()


class Repo:
    """A bare origin and a clone of it, with main at v0.1.1 and the stamp script present."""

    def __init__(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="cut-release-test-")
        root = Path(self.tmp.name)
        self.origin, self.work = root / "origin.git", root / "work"
        sh(root, "git", "init", "-q", "--bare", "-b", "main", str(self.origin))
        sh(root, "git", "clone", "-q", str(self.origin), str(self.work))
        for key, value in (("user.email", "t@example.com"), ("user.name", "t"), ("commit.gpgsign", "false")):
            sh(self.work, "git", "config", key, value)
        for name, text in MANIFESTS.items():
            self.write(name, text.format(v="0.1.1"))
        self.write(cr.STAMP_SCRIPT, (ROOT / cr.STAMP_SCRIPT).read_text())
        self.tag_commit = self.commit("v0.1.1 content")
        sh(self.work, "git", "tag", "v0.1.1")
        sh(self.work, "git", "push", "-q", "origin", "main", "--tags")

    def write(self, name: str, text: str) -> None:
        path = self.work / name
        path.parent.mkdir(parents=True, exist_ok=True)
        path.write_text(text)

    def commit(self, subject: str, name: str | None = None) -> str:
        if name:
            self.write(name, subject + "\n")
        sh(self.work, "git", "add", "-A")
        sh(self.work, "git", "commit", "-q", "--allow-empty", "-m", subject)
        return sh(self.work, "git", "rev-parse", "HEAD")

    def push(self) -> None:
        sh(self.work, "git", "push", "-q", "origin", "HEAD:main", "--tags")
        sh(self.work, "git", "fetch", "-q", "origin")

    def plan(self, **kwargs: object) -> dict[str, str]:
        return cr.plan(cwd=self.work, **kwargs)

    def close(self) -> None:
        self.tmp.cleanup()


def refused(call) -> str:
    try:
        call()
    except cr.Refused as error:
        return str(error)
    raise AssertionError("expected Refused")


# --- plan ------------------------------------------------------------------------------------------------------------


def test_default_is_the_next_patch_at_mains_head() -> None:
    repo = Repo()
    try:
        head = repo.commit("engine change", "engine/src/lib.rs")
        repo.push()
        out = repo.plan()
        assert out["go"] == "true" and out["version"] == "v0.1.2" and out["sha"] == head, out
        assert out["prev_tag"] == "v0.1.1" and out["resume"] == "false"
    finally:
        repo.close()


def test_a_record_released_version_commit_is_never_the_candidate() -> None:
    # It is pushed with the workflow's token, which starts no CI: no gate could ever pass on it.
    repo = Repo()
    try:
        real = repo.commit("engine change", "engine/src/lib.rs")
        repo.commit(f"{cr.RECORD_SUBJECT}0.1.1", "server/pyproject.toml")
        repo.push()
        assert repo.plan()["sha"] == real
    finally:
        repo.close()


def test_an_explicit_version_must_be_newer_and_an_existing_tag_is_finished_not_moved() -> None:
    repo = Repo()
    try:
        head = repo.commit("change", "server/zerg/a.py")
        repo.push()
        assert "not newer" in refused(lambda: repo.plan(version="0.1.0"))
        assert repo.plan(version="v0.1.1")["resume"] == "true"  # an existing tag is finished (idempotent), not recut
        assert repo.plan(version="0.2.0")["version"] == "v0.2.0"

        sh(repo.work, "git", "tag", "v0.1.2", head)
        later = repo.commit("later", "server/zerg/b.py")
        repo.push()
        resumed = repo.plan(version="v0.1.2")
        assert resumed["resume"] == "true" and resumed["sha"] == head, resumed
        assert "tags never move" in refused(lambda: repo.plan(version="v0.1.2", sha=later))
        assert repo.plan()["version"] == "v0.1.3"
    finally:
        repo.close()


def test_refuses_what_is_not_new_on_main() -> None:
    repo = Repo()
    try:
        assert "already released as v0.1.1" in refused(lambda: repo.plan())
        sh(repo.work, "git", "checkout", "-q", "-b", "topic")
        topic = repo.commit("topic", "server/zerg/t.py")
        assert "not on origin/main" in refused(lambda: repo.plan(sha=topic))
    finally:
        repo.close()


def test_refuses_a_commit_whose_builds_would_not_take_the_tags_version() -> None:
    repo = Repo()
    try:
        sh(repo.work, "git", "rm", "-q", cr.STAMP_SCRIPT)
        repo.commit("drop the stamp script")
        repo.push()
        assert "predates" in refused(lambda: repo.plan())
    finally:
        repo.close()


def test_the_nightly_run_releases_main_only_when_what_ships_changed() -> None:
    repo = Repo()
    try:
        repo.commit("docs", "docs/readme.md")
        repo.commit("engine tests", "engine/tests/t.rs")
        repo.push()
        quiet = repo.plan(nightly=True)
        assert quiet["go"] == "false" and "nothing that ships" in quiet["reason"], quiet

        shipped = repo.commit("cli change", "server/zerg/cli/x.py")
        repo.commit("more docs", "docs/b.md")
        repo.push()
        go = repo.plan(nightly=True)
        assert go["go"] == "true" and go["version"] == "v0.1.2", go
        assert cr.is_ancestor(shipped, go["sha"], repo.work), go
    finally:
        repo.close()


def test_a_record_released_version_commit_does_not_make_later_pushes_releasable() -> None:
    # It touches the manifests (release inputs) after every release; counting it would release every later push.
    repo = Repo()
    try:
        repo.commit(f"{cr.RECORD_SUBJECT}0.1.1", "server/pyproject.toml")
        repo.commit("docs", "docs/a.md")
        repo.push()
        quiet = repo.plan(nightly=True)
        assert quiet["go"] == "false" and "nothing that ships" in quiet["reason"], quiet
        repo.commit("engine", "engine/src/lib.rs")
        repo.push()
        assert repo.plan(nightly=True)["go"] == "true"
    finally:
        repo.close()


def test_moving_a_shipped_file_out_of_the_package_counts_as_a_deletion() -> None:
    repo = Repo()
    try:
        base = repo.commit("add module", "web/src/module.ts")
        sh(repo.work, "git", "mv", "web/src/module.ts", "example.ts")
        head = repo.commit("move to example")
        assert cr.shipped_changes(base, head, repo.work) == ["web/src/module.ts"]
    finally:
        repo.close()


def test_release_and_local_refresh_inputs() -> None:
    for path in ("runtime-host/Cargo.lock", "runtime-host/.cargo/config.toml",
                 "runtime-host/crates/longhouse-runtime/src/main.rs",
                 "runtime-host/crates/longhouse-searchd/src/main.rs", "runtime-host/crates/longhouse-catalog-core/src/lib.rs"):
        assert cr.is_release_input(path) and cr.is_refresh_input(path), path
    assert cr.is_release_input("scripts/install.sh") and not cr.is_refresh_input("scripts/install.sh")
    for path in ("web/vite.config.ts", "web/scripts/prerender-page.mjs", "video/src/demo/index.ts",
                 "web/public/a.test.ts", "engine/src/daemon/mod.rs", "server/zerg/runtime.py"):
        assert cr.is_refresh_input(path), path
    for path in ("web/src/a.test.tsx", "config/shell-salience-fixtures.json", "engine/README.md"):
        assert not cr.is_release_input(path), path


def test_release_inputs() -> None:
    for path in ("engine/src/main.rs", "server/zerg/cli/main.py", "web/src/App.tsx", "desktop/x.swift",
                 "scripts/install.sh", "server/pyproject.toml", "config/models.json"):
        assert cr.is_release_input(path), path
    for path in ("engine/tests/a.rs", "server/zerg/qa/x.py", "server/tests_lite/t.py", "docs/a.md", "ios/App.swift",
                 ".github/workflows/ci.yml"):
        assert not cr.is_release_input(path), path


# --- waiting on the publish workflows --------------------------------------------------------------------------------


class FakeGitHub:
    def __init__(self, answers: list[list[dict]]) -> None:
        self.answers, self.calls = answers, []

    def runs_for(self, workflow: str, version: str) -> list[dict]:
        return self.answers.pop(0) if len(self.answers) > 1 else self.answers[0]

    def gh(self, *args: str, **_: object) -> str:
        self.calls.append(list(args))
        return ""


def run_info(status: str, conclusion: str | None = None, attempt: int = 1) -> dict:
    return {"databaseId": 7, "status": status, "conclusion": conclusion, "url": "https://example/7", "attempt": attempt}


def wait(fake: FakeGitHub, *, rerun_failed: bool = False, fields: tuple[str, ...] = ("tag_name={v}",)) -> dict:
    original = cr.gh_retry
    cr.gh_retry = fake.gh
    try:
        clock = iter(range(0, 10_000, 60))
        return cr.wait_for_run("publish.yml", "v0.1.2", 3600, fields, rerun_failed=rerun_failed,
                               runs_for=fake.runs_for, clock=lambda: next(clock), sleep=lambda _: None)
    finally:
        cr.gh_retry = original


def test_resuming_an_existing_tag_never_pushes_or_deletes_it() -> None:
    assert "needs.plan.outputs.resume == 'true' && needs.plan.outputs.version" in WORKFLOW
    assert "Pin the candidate\n        if: needs.plan.outputs.resume != 'true'" in WORKFLOW
    assert "Unpin the candidate\n        if: always() && needs.plan.outputs.resume != 'true'" in WORKFLOW
    assert '--delete "refs/heads/$CANDIDATE_REF"' in WORKFLOW


def test_a_missing_publish_run_is_dispatched_once_on_the_tag() -> None:
    # A release made with the workflow's own token fires no `release` event: the dispatch is the normal path.
    fake = FakeGitHub([[], [], [run_info("in_progress")], [run_info("completed", "success")]])
    assert wait(fake)["conclusion"] == "success"
    assert fake.calls == [["workflow", "run", "publish.yml", "-R", cr.REPO, "--ref", "v0.1.2", "-f", "tag_name=v0.1.2"]]


def test_an_existing_publish_run_is_reused_and_a_failure_stops_the_release() -> None:
    fake = FakeGitHub([[run_info("completed", "success")]])
    wait(fake)
    assert fake.calls == []
    fake = FakeGitHub([[run_info("completed", "failure")]])
    message = str(_raises(lambda: wait(fake)))
    assert "concluded failure" in message and "https://example/7" in message and fake.calls == []


def test_a_rerun_of_cut_release_reruns_a_failed_publish_run_once() -> None:
    fake = FakeGitHub([[run_info("completed", "failure")], [run_info("in_progress", attempt=2)],
                       [run_info("completed", "success", attempt=2)]])
    assert wait(fake, rerun_failed=True)["conclusion"] == "success"
    assert fake.calls == [["run", "rerun", "7", "-R", cr.REPO, "--failed"]]
    fake = FakeGitHub([[run_info("completed", "failure")], [run_info("completed", "failure", attempt=2)]])
    _raises(lambda: wait(fake, rerun_failed=True))
    assert len(fake.calls) == 1


def test_retry_only_unassigned_hosted_jobs_and_ignore_a_stale_attempt() -> None:
    original = cr.gh_retry
    message = "The job was not acquired by Runner of type hosted even after multiple attempts"
    failed = run_info("completed", "cancelled", attempt=3)
    fake = FakeGitHub([[failed], [failed], [run_info("completed", "success", attempt=4)]])
    jobs = [{"id": 8, "conclusion": "cancelled", "steps": [], "runner_name": ""}, {"conclusion": "success"}]
    def gh(*args):
        fake.gh(*args)
        if args[0] == "api":
            if "annotations" in args[1]:
                assert args[1].endswith("/check-runs/8/annotations")
                return json.dumps([{"message": message}])
            assert re.search(r"/runs/7/attempts/[0-9]+/jobs", args[1])
            return json.dumps({"jobs": jobs, "total_count": len(jobs)})
        return ""
    try:
        cr.gh_retry = gh
        def check():
            return cr.wait_for_run(cr.UPGRADE_CHECK[0], "v0.1.2", 60, (), rerun_failed=False,
                                   runs_for=fake.runs_for, sleep=lambda _: None)
        assert check()["attempt"] == 4
        assert [c for c in fake.calls if c[0] == "run"] == [["run", "rerun", "7", "-R", cr.REPO, "--failed"]]
        fake.calls.clear()
        fake.answers = [[failed]]
        jobs.append({"conclusion": "failure", "steps": [{"name": "test"}]})
        _raises(check)
        jobs.pop()
        message = "The run was cancelled by a user"
        _raises(check)
        assert not any(c[0] == "run" for c in fake.calls)
        message = "The job was not acquired by Runner of type hosted"
        fake.answers = [[run_info("completed", "failure", attempt=n)] for n in range(6, 10)]
        _raises(check)
        assert len([c for c in fake.calls if c[0] == "run"]) == 3
    finally:
        cr.gh_retry = original


def test_resume_recovers_existing_install_runs_before_readiness_only_on_public_tags() -> None:
    step = WORKFLOW.index("- name: Recover checks already started")
    assert step < WORKFLOW.index("- name: Wait for CI, Release, Launch Gate and the canary")
    block = WORKFLOW[step:].split("- name:")[1]
    assert "env.DRY_RUN != 'true' && needs.plan.outputs.resume == 'true'" in block and "--resume-only" in block
    original = cr.tag_runs, cr.gh_retry, cr.wait_for_run
    calls = []
    try:
        cr.wait_for_run = lambda workflow, *args, **kwargs: calls.append(workflow)
        cr.tag_runs = lambda workflow, version: []
        cr.release_check("v0.1.2", rerun_failed=False, resume_only=True)
        cr.tag_runs = lambda workflow, version: [run_info("completed", "failure")]
        cr.gh_retry = lambda *args: '{"isDraft": true}'
        cr.release_check("v0.1.2", rerun_failed=False, resume_only=True)
        assert not calls
        cr.gh_retry = lambda *args: '{"isDraft": false}'
        cr.release_check("v0.1.2", rerun_failed=False, resume_only=True)
        assert sorted(calls) == ["launch-gate.yml", "verify-machine-upgrade.yml", "verify-release-install.yml"]
    finally:
        cr.tag_runs, cr.gh_retry, cr.wait_for_run = original


def test_published_checks_overlap_and_install_failures_are_fatal() -> None:
    from threading import Barrier
    original = cr.wait_for_run
    started = Barrier(3, timeout=5)
    def verify(workflow, *args, **kwargs):
        started.wait()
        if workflow == failing:
            raise cr.Refused("fixture error")
    try:
        cr.wait_for_run = verify
        failing = cr.UPGRADE_CHECK[0]
        cr.release_check("v0.1.2", rerun_failed=False)
        for failing in (cr.INSTALL_CHECK[0], cr.RELEASE_CHECK[0]):
            _raises(lambda: cr.release_check("v0.1.2", rerun_failed=False))
    finally:
        cr.wait_for_run = original


def test_verifier_uses_current_harness_for_one_exact_release() -> None:
    original = cr.gh_retry
    try:
        for workflow, _, fields in (cr.INSTALL_CHECK, cr.UPGRADE_CHECK):
            title = cr.VERIFIERS[workflow]
            yml = (ROOT / ".github/workflows" / workflow).read_text()
            assert f'run-name: "{title} ${{{{ inputs.{fields[0].split("=")[0]} }}}}"' in yml
            good = {"displayTitle": title + " v0.1.2", **run_info("completed", "success")}
            wrong = {**good, "displayTitle": title + " v0.1.20"}
            fake = FakeGitHub([])
            answers = iter([[wrong], [wrong, good]])
            def gh(*args):
                fake.gh(*args)
                return json.dumps(next(answers)) if args[:2] == ("run", "list") else ""
            cr.gh_retry = gh
            result = cr.wait_for_run(workflow, "v0.1.2", 60, fields, rerun_failed=False, sleep=lambda _: None)
            assert result == good
            assert fake.calls[1][-4:] == ["--ref", "main", "-f", fields[0].format(v="v0.1.2")]
    finally:
        cr.gh_retry = original


def test_the_launch_gate_release_check_runs_only_after_the_artifacts_exist() -> None:
    # On the `release` event it gave up waiting while notarization ran (v0.1.87).
    workflow, _, fields = cr.RELEASE_CHECK
    assert workflow == "launch-gate.yml" and "release_tag={v}" in fields
    fake = FakeGitHub([[], [run_info("completed", "success")]])
    wait(fake, fields=fields)
    assert fake.calls[0][-6:] == ["-f", "release_tag=v0.1.2", "-f", "run_extended_hosted_matrix=false",
                                  "-f", "run_ci_self_hosted=false"]
    order = [WORKFLOW.index(step) for step in ("Tag, release and publish",
                                               "Verify assets, the checksum signature and notarization",
                                               "Publish the release",
                                               "Install the published release (Launch Gate)")]
    assert order == sorted(order)
    gate = (ROOT / ".github" / "workflows" / "launch-gate.yml").read_text()
    assert not re.search(r"(?m)^  release:", gate)
    assert "github.event.release" not in gate


def test_the_candidate_is_upgraded_to_on_both_platforms_before_launch_readiness() -> None:
    workflow, _, fields = cr.UPGRADE_CHECK
    assert workflow == "verify-machine-upgrade.yml" and fields == ("to_tag={v}",)
    fake = FakeGitHub([[], [run_info("completed", "success")]])
    wait(fake, fields=fields)
    assert fake.calls[0][-2:] == ["-f", "to_tag=v0.1.2"]
    order = [WORKFLOW.index(step) for step in ("Install the published release (Launch Gate)",
                                               "args=(release-check --version",
                                               "Launch readiness of the published release")]
    assert order == sorted(order)
    upgrade = (ROOT / ".github" / "workflows" / "verify-machine-upgrade.yml").read_text()
    assert "ubuntu-latest" in upgrade and "macos-latest" in upgrade


def _raises(call):
    try:
        call()
    except cr.Refused as error:
        return error
    raise AssertionError("expected Refused")


# --- verification ----------------------------------------------------------------------------------------------------


def test_verification_names_missing_assets_and_unnotarized_builds() -> None:
    assets = ["longhouse-0.1.2-py3-none-any.whl", "longhouse-engine-darwin-arm64", "longhouse-engine-linux-x64",
              "longhouse-catalogd-darwin-arm64", "longhouse-catalogd-linux-x64", "longhouse-searchd-darwin-arm64",
              "longhouse-searchd-linux-x64", "longhouse-runtime-darwin-arm64.tar.gz",
              "longhouse-runtime-linux-x64.tar.gz", "longhouse-runtime-linux-arm64.tar.gz",
              "Longhouse-macos-arm64.dmg", "local-runtime-macos-packaging.json",
              "local-runtime-checksums.txt", "local-runtime-checksums.txt.sig"]
    assert cr.missing_assets("v0.1.2", assets) == []
    assert cr.missing_assets("v0.1.2", [a for a in assets if "catalogd" not in a]) == [
        "longhouse-catalogd-darwin-arm64", "longhouse-catalogd-linux-x64"]
    assert cr.missing_assets("v0.1.3", assets) == ["longhouse-0.1.3-py3-none-any.whl"]
    assert cr.missing_assets("v0.1.2", assets[:-1]) == ["local-runtime-checksums.txt.sig"]
    assert cr.notarization_problems({"notarization_status": "notarized", "public_download_notarization_status": "notarized"}) == []
    assert cr.notarization_problems({"notarization_status": "notarized"}) == ["public_download_notarization_status=None"]


# --- recording the released version on main ----------------------------------------------------------------------------


def test_record_version_pushes_one_commit_and_survives_a_lost_race() -> None:
    repo = Repo()
    try:
        repo.commit("work", "server/zerg/a.py")
        repo.push()
        assert cr.record_version("v0.1.2", dry_run=True, cwd=repo.work) == ""
        assert sh(repo.origin, "git", "log", "-1", "--format=%s", "main") == "work"

        # Another push won the race: the origin rejects the first attempt once.
        hook = repo.origin / "hooks" / "pre-receive"
        hook.write_text(
            "#!/bin/sh\n"
            f"if [ ! -e {repo.tmp.name}/raced ]; then touch {repo.tmp.name}/raced; exit 1; fi\n"
        )
        hook.chmod(0o755)
        original_sleep = cr.time.sleep
        cr.time.sleep = lambda _: None
        try:
            pushed = cr.record_version("v0.1.2", dry_run=False, cwd=repo.work)
        finally:
            cr.time.sleep = original_sleep
        assert pushed and sh(repo.origin, "git", "rev-parse", "main") == pushed
        assert sh(repo.origin, "git", "log", "-1", "--format=%s%n%an", "main") == f"{cr.RECORD_SUBJECT}0.1.2\ngithub-actions[bot]"
        changed = sh(repo.origin, "git", "diff", "--name-only", "main^", "main").splitlines()
        assert sorted(changed) == sorted(MANIFESTS), changed
        assert cr.record_version("v0.1.2", dry_run=False, cwd=repo.work) == ""  # main already declares it
        # A rerun of a superseded release never walks main back to an older version.
        assert cr.record_version("v0.1.1", dry_run=False, cwd=repo.work) == ""
        assert sh(repo.origin, "git", "rev-parse", "main") == pushed
        assert sh(repo.work, "git", "worktree", "list", "--porcelain").count("worktree ") == 1  # scratch removed
    finally:
        repo.close()


# --- the workflow ------------------------------------------------------------------------------------------------------


def test_the_workflow_runs_one_release_at_a_time_and_the_automatic_trigger_is_nightly() -> None:
    assert "cancel-in-progress: false" in WORKFLOW
    assert "workflow_run:" not in WORKFLOW, "a release after every push is what the nightly replaced"
    assert '    - cron: "17 8 * * *"' in WORKFLOW
    plan = WORKFLOW[WORKFLOW.index("  plan:"):WORKFLOW.index("  release:")]
    assert "NIGHTLY: ${{ github.event_name == 'schedule' }}" in plan
    assert "args+=(--nightly)" in plan
    for step in ("Tag, release and publish", "Install the published release (Launch Gate)",
                 "Launch readiness of the published release"):
        block = WORKFLOW[WORKFLOW.index(f"- name: {step}"):]
        assert block.splitlines()[1].strip() == "if: env.DRY_RUN != 'true'", step
    record = WORKFLOW[WORKFLOW.index("- name: Record the released version on main"):]
    assert "--dry-run" in record.split("- name:")[1]


def test_the_pre_release_gate_is_the_one_the_laptop_release_used() -> None:
    gate = WORKFLOW[WORKFLOW.index("- name: Wait for CI, Release, Launch Gate and the canary"):]
    gate = gate[: gate.index("- name: Tag, release and publish")]
    for workflow in ('"CI"', '"Release"', '"Launch Gate"'):
        assert f"--required-workflow {workflow}" in gate
    for flag in ("--skip-release", "--skip-public-package", "--skip-runtime-artifacts", "--skip-demo",
                 "--accept-covering --redispatch-superseded 2", "--timeout 7200"):
        assert flag in gate, flag
    assert "--skip-live" not in gate


def test_release_builds_stamp_the_tags_version_after_the_identity() -> None:
    for name, count in (("release-wheel.yml", 1), ("local-runtime-release.yml", 3)):
        text = (ROOT / ".github" / "workflows" / name).read_text()
        assert text.count('stamp_release_version.py "$RELEASE_TAG"') == count, name
        for identity, stamp in zip(re.finditer("generate_build_identity.py", text), re.finditer("stamp_release_version.py", text)):
            assert identity.start() < stamp.start(), name
        assert 'GITHUB_REF="refs/tags/${RELEASE_TAG}" python3 scripts/build/generate_build_identity.py' in text, name


def test_heavy_build_lock_reports_holder_and_times_out() -> None:
    import os, shutil, subprocess, tempfile, time

    if shutil.which("lockf") is None:
        return
    with tempfile.TemporaryDirectory() as tmpdir:
        lock_path = Path(tmpdir) / "heavy-build.lock"
        holder = subprocess.Popen(
            ["lockf", "-k", str(lock_path), "sleep", "30"],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        try:
            deadline = time.monotonic() + 5.0
            while time.monotonic() < deadline:
                probe = subprocess.run(
                    ["lockf", "-k", "-t", "0", str(lock_path), "true"],
                    capture_output=True,
                )
                if probe.returncode != 0:
                    break
                time.sleep(0.05)
            else:
                raise AssertionError("lockf holder did not acquire lock in time")

            env = os.environ.copy()
            env["LONGHOUSE_HEAVY_BUILD_LOCK"] = str(lock_path)
            env["LONGHOUSE_HEAVY_BUILD_LOCK_TIMEOUT_SECS"] = "1"
            result = subprocess.run(
                [
                    "bash",
                    "-c",
                    f"source {ROOT / 'scripts/lib/heavy-build-lock.sh'} && lh_run_heavy true",
                ],
                env=env,
                capture_output=True,
                text=True,
            )
            assert result.returncode == 75, (result.returncode, result.stdout, result.stderr)
            assert "Timed out after 1s waiting for" in result.stderr, result.stderr
            assert f"{holder.pid}" in result.stderr or "sleep 30" in result.stderr, result.stderr
        finally:
            holder.terminate()
            holder.wait(timeout=5)



def test_a_release_is_a_draft_until_every_asset_is_signed_and_verified() -> None:
    # Releases are immutable once published, so every asset lands on the draft first (cut_release.ensure_release).
    source = (ROOT / "scripts" / "ops" / "cut_release.py").read_text(encoding="utf-8")
    assert '"--verify-tag", "--draft", "--prerelease"' in source
    assert "local-runtime-checksums.txt.sig" in cr.REQUIRED_ASSETS and "local-runtime-checksums.txt" in cr.REQUIRED_ASSETS
    # The install check moved out of local-runtime-release.yml (a draft cannot be installed) to after publishing.
    assert cr.INSTALL_CHECK[0] == "verify-release-install.yml"
    calls: list[str] = []
    original = cr.wait_for_run
    cr.wait_for_run = lambda workflow, *args, **kwargs: calls.append(workflow)
    try:
        cr.release_check("v0.1.2", rerun_failed=False)
    finally:
        cr.wait_for_run = original
    assert sorted(calls) == ["launch-gate.yml", "verify-machine-upgrade.yml", "verify-release-install.yml"]


def test_the_release_workflows_never_upload_to_a_published_release() -> None:
    workflows = ROOT / ".github" / "workflows"
    for name in ("release-wheel.yml", "publish.yml", "local-runtime-release.yml"):
        text = (workflows / name).read_text(encoding="utf-8")
        triggers = "\n" + text.split("\non:\n", 1)[1].split("\njobs:", 1)[0]
        assert "\n  release:" not in triggers, name  # only Cut Release starts them
    wheel = (workflows / "release-wheel.yml").read_text(encoding="utf-8")
    assert "bun install --frozen-lockfile" in wheel and 'gh release upload "$RELEASE_TAG"' in wheel
    wheel_jobs = wheel.split("\njobs:", 1)[1]
    assert "environment:" not in wheel_jobs and "id-token" not in wheel_jobs and "pypi" not in wheel_jobs.lower()
    # The pypi environment and its id-token never run repository code, and upload only a published, immutable
    # release's own wheel.
    publish = (workflows / "publish.yml").read_text(encoding="utf-8")
    assert "github.event.release" not in publish
    assert "environment: pypi" in publish and "id-token: write" in publish
    assert "actions/checkout" not in publish and "run: python" not in publish and "uv " not in publish
    assert '!= "false true"' in publish and "releases/tags/$RELEASE_TAG" in publish
    assert "gh release upload" not in publish
    runtime = (workflows / "local-runtime-release.yml").read_text(encoding="utf-8")
    assert "verify-install-from-release" not in runtime
    sign = runtime[runtime.index("  sign-checksums:"):]
    assert "runs-on: ubuntu-latest" in sign and "environment: release-signing" in sign
    assert "secrets.RELEASE_SIGNING_KEY" in sign and "sha256sum --strict --check" in sign
    # Every listed binary needs this tag's build provenance from this workflow before anything is signed.
    assert "gh attestation verify" in sign and "local-runtime-release.yml" in sign and 'refs/tags/$RELEASE_TAG' in sign
    assert sign.index("gh attestation verify") < sign.index("openssl dgst -sha256 -sign")
    assert "printf 'longhouse release %s\\n' \"$RELEASE_TAG\"" in sign


def test_verify_refuses_a_manifest_the_release_key_did_not_sign() -> None:
    with tempfile.TemporaryDirectory() as scratch:
        root = Path(scratch)
        key, pub = root / "key.pem", root / "pub.pem"
        subprocess.run(["openssl", "ecparam", "-name", "prime256v1", "-genkey", "-noout", "-out", str(key)],
                       check=True, capture_output=True)
        subprocess.run(["openssl", "pkey", "-in", str(key), "-pubout", "-out", str(pub)], check=True, capture_output=True)
        manifest = root / "local-runtime-checksums.txt"
        manifest.write_text(f"{'a' * 64}  longhouse-engine-linux-x64\n", encoding="utf-8")
        signed = root / "signed"  # what sign-checksums signs: the tag line, then the manifest
        signed.write_bytes(b"longhouse release v0.1.2\n" + manifest.read_bytes())
        subprocess.run(["openssl", "dgst", "-sha256", "-sign", str(key), "-out", f"{manifest}.sig", str(signed)],
                       check=True, capture_output=True)
        original = cr.gh_retry
        cr.gh_retry = lambda *args, **kwargs: ""  # the files are already in scratch
        try:
            assert cr.checksums_signature_problem(root, "v0.1.2", pub) == ""
            # The same manifest and signature under another tag (a downgrade served as v9.9.9) do not verify.
            assert "not signed by the release key" in cr.checksums_signature_problem(root, "v9.9.9", pub)
            manifest.write_text(f"{'b' * 64}  longhouse-engine-linux-x64\n", encoding="utf-8")
            assert "not signed by the release key" in cr.checksums_signature_problem(root, "v0.1.2", pub)
            # The pinned key never verifies a manifest signed by another key.
            manifest.write_text(f"{'a' * 64}  longhouse-engine-linux-x64\n", encoding="utf-8")
            assert "not signed by the release key" in cr.checksums_signature_problem(root, "v0.1.2")
        finally:
            cr.gh_retry = original


def test_finalize_publishes_the_draft_and_keeps_it_a_prerelease() -> None:
    views = iter(['{"isDraft": true, "isPrerelease": true, "url": "u"}', '{"isDraft": false, "isPrerelease": true, "url": "u"}'])
    calls: list[list[str]] = []

    def fake(*args: str, **_: object) -> str:
        calls.append(list(args))
        if args[:2] == ("release", "view"):
            return next(views)
        if args[0] == "api":
            return '{"immutable": true}'
        return ""

    original = cr.gh_retry
    cr.gh_retry = fake
    try:
        cr.finalize("v0.1.2")
    finally:
        cr.gh_retry = original
    assert ["release", "edit", "v0.1.2", "-R", cr.REPO, "--draft=false", "--prerelease"] in calls



def test_the_candidate_gets_a_ci_run_no_main_push_can_cancel() -> None:
    """A queued main CI run is replaced by the next push; one dispatched on the candidate branch has its own group."""
    original = cr.gh_retry

    def scenario(existing: list[dict[str, str]]) -> list[list[str]]:
        calls: list[list[str]] = []
        listed = list(existing)

        def fake(*args: str, **_: object) -> str:
            calls.append(list(args))
            if args[:2] == ("workflow", "run"):
                listed.insert(0, {"databaseId": "99", "status": "queued", "conclusion": ""})
            return json.dumps(listed) if args[:2] == ("run", "list") else ""

        cr.gh_retry = fake
        try:
            cr.candidate_ci("a" * 40, "release-candidate/v0.1.2")
        finally:
            cr.gh_retry = original
        return [call for call in calls if call[:2] == ["workflow", "run"]]

    dispatch = [["workflow", "run", "contract-first-ci.yml", "-R", cr.REPO, "--ref", "release-candidate/v0.1.2"]]
    assert scenario([]) == dispatch
    assert scenario([{"databaseId": "1", "status": "completed", "conclusion": "cancelled"},
                     {"databaseId": "2", "status": "queued", "conclusion": ""}]) == dispatch
    assert scenario([{"databaseId": "3", "status": "completed", "conclusion": "success"}]) == []
    assert scenario([{"databaseId": "4", "status": "in_progress", "conclusion": ""}]) == []
    # The dispatched run is listed a few polls late: candidate_ci waits for it, so launch-readiness never reads the
    # older failed run as the newest one.
    polls = iter([[{"databaseId": "5", "status": "completed", "conclusion": "failure"}]] * 3
                 + [[{"databaseId": "6", "status": "queued", "conclusion": ""},
                     {"databaseId": "5", "status": "completed", "conclusion": "failure"}]])
    seen: list[str] = []

    def late(*args: str, **_: object) -> str:
        seen.append(args[0])
        return json.dumps(next(polls)) if args[:2] == ("run", "list") else ""

    original_poll = cr.CI_DISPATCH_LIST_POLL
    cr.gh_retry, cr.CI_DISPATCH_LIST_POLL = late, 0
    try:
        cr.candidate_ci("a" * 40, "release-candidate/v0.1.2")
    finally:
        cr.gh_retry, cr.CI_DISPATCH_LIST_POLL = original, original_poll
    assert seen == ["run", "workflow", "run", "run", "run"]
    # The workflow asks for it right after pinning the candidate branch.
    workflow = (ROOT / ".github" / "workflows" / "cut-release.yml").read_text(encoding="utf-8")
    assert workflow.index('cut_release.py ci --sha "$SHA" --ref "$CANDIDATE_REF"') < workflow.index("launch-readiness.py")


def test_pypi_gets_the_wheel_only_after_github_publishes_the_release() -> None:
    """v0.1.96 reached PyPI while its GitHub release stayed a draft that verify refused to publish."""
    workflow = (ROOT / ".github" / "workflows" / "cut-release.yml").read_text(encoding="utf-8")
    steps = [name.strip() for name in re.findall(r"^      - name: (.+)$", workflow, re.MULTILINE)]
    order = [steps.index(name) for name in ("Tag, release and publish", "Verify assets, the checksum signature and notarization",
                                            "Publish the release", "Upload the wheel to PyPI")]
    assert order == sorted(order), steps
    assert 'cut_release.py "${args[@]}"' in workflow and "args=(pypi --version" in workflow
    # The build step dispatches the wheel build, never the PyPI upload.
    assert [name for name, _, _ in cr.PUBLISH_WORKFLOWS] == ["release-wheel.yml", "local-runtime-release.yml"]
    assert cr.PYPI_UPLOAD[0] == "publish.yml"

    calls: list[str] = []
    original_gh, original_wait = cr.gh_retry, cr.wait_for_run
    cr.wait_for_run = lambda workflow, *args, **kwargs: calls.append(workflow)
    try:
        cr.gh_retry = lambda *a, **k: '{"isDraft": true}'
        try:
            cr.pypi("v0.1.2", rerun_failed=False)
        except cr.Refused:
            pass
        else:
            raise AssertionError("a draft release must not reach PyPI")
        assert calls == []
        cr.gh_retry = lambda *a, **k: '{"isDraft": false}'
        cr.pypi("v0.1.2", rerun_failed=False)
        assert calls == ["publish.yml"]
    finally:
        cr.gh_retry, cr.wait_for_run = original_gh, original_wait


if __name__ == "__main__":
    tests = [value for name, value in sorted(globals().items()) if name.startswith("test_") and callable(value)]
    for test in tests:
        test()
    print(f"release tests passed ({len(tests)})")
