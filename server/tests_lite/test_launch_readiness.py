from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest


def _load_module():
    repo_root = Path(__file__).resolve().parents[2]
    script = repo_root / "scripts" / "ops" / "launch-readiness.py"
    spec = importlib.util.spec_from_file_location("launch_readiness", script)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = module
    spec.loader.exec_module(module)
    return module


def test_latest_run_by_workflow_keeps_newest_run_id():
    mod = _load_module()

    latest = mod.latest_run_by_workflow(
        [
            {"workflowName": "CI", "databaseId": 30111752592, "status": "completed", "conclusion": "cancelled"},
            {"workflowName": "CI", "databaseId": 30111753300, "status": "completed", "conclusion": "success"},
            {"workflowName": "Launch Gate", "databaseId": 12, "status": "in_progress"},
            {"workflowName": "CI", "databaseId": 11, "status": "completed"},
        ]
    )

    assert latest["Launch Gate"]["databaseId"] == 12
    assert latest["CI"]["databaseId"] == 30111753300


def test_live_surface_requires_build_commit(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"

    monkeypatch.setattr(
        mod,
        "fetch_json_url",
        lambda url: {"status": "ok", "build": {"commit": sha}},
    )

    check = mod.check_live_surface("demo", "https://example.test/api/health", sha)

    assert check.ok is True
    assert check.name == "live:demo"


def test_live_surface_fails_when_commit_differs(monkeypatch):
    mod = _load_module()

    monkeypatch.setattr(
        mod,
        "fetch_json_url",
        lambda url: {"status": "ok", "build": {"commit": "a1160df0704b72763ed8e5cf252d2fc2819b5e5b"}},
    )

    check = mod.check_live_surface("demo", "https://example.test/api/health", "3b403158")

    assert check.ok is False
    assert "a1160df0" in check.detail


def test_live_surface_rejects_truncated_build_commit(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"

    monkeypatch.setattr(
        mod,
        "fetch_json_url",
        lambda url: {"status": "ok", "build": {"commit": "3b403158"}},
    )

    check = mod.check_live_surface("demo", "https://example.test/api/health", sha)

    assert check.ok is False


def test_required_workflow_must_succeed(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    payload = [
        {
            "workflowName": "Launch Gate",
            "databaseId": 12,
            "status": "completed",
            "conclusion": "skipped",
            "headSha": sha,
            "url": "https://example.test/run/12",
        }
    ]

    monkeypatch.setattr(
        mod,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout=json.dumps(payload), stderr=""),
    )

    checks = mod.check_workflows("cipher982/longhouse", sha, ("Launch Gate",))

    assert checks == [
        mod.Check("workflow:Launch Gate", "failed", "run 12 completed/skipped https://example.test/run/12", failed_run=(12, 1))
    ]


def test_missing_required_workflow_includes_dispatch_hint(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"

    monkeypatch.setattr(
        mod,
        "run",
        lambda *args, **kwargs: SimpleNamespace(returncode=0, stdout="[]", stderr=""),
    )

    checks = mod.check_workflows("cipher982/longhouse", sha, ("Launch Gate",))

    assert checks == [
        mod.Check(
            "workflow:Launch Gate",
            "missing",
            "no exact-SHA run found",
            hint=(
                "No exact-SHA evidence exists for this required workflow. "
                "It may be path-filtered for this commit; dispatch it on a branch or tag "
                "that points at 3b4031587155: "
                "gh workflow run launch-gate.yml -R cipher982/longhouse --ref <branch-or-tag>"
            ),
        )
    ]


def test_workflow_dispatch_hint_files_exist():
    mod = _load_module()
    repo_root = Path(__file__).resolve().parents[2]

    for workflow_file in mod.WORKFLOW_DISPATCH_FILES.values():
        assert (repo_root / ".github" / "workflows" / workflow_file).exists()


def test_default_workflows_use_release_artifact_evidence():
    mod = _load_module()

    assert "Local Runtime Binary Release" in mod.DEFAULT_REQUIRED_WORKFLOWS
    assert "Installer Validation Ring" not in mod.DEFAULT_REQUIRED_WORKFLOWS


def test_human_output_prints_hints(capsys):
    mod = _load_module()

    mod.print_human([mod.Check("workflow:Launch Gate", "missing", "no exact-SHA run found", hint="dispatch it")])

    captured = capsys.readouterr()
    assert "FAIL workflow:Launch Gate: no exact-SHA run found" in captured.out
    assert "HINT dispatch it" in captured.out


def test_wait_mode_exits_on_terminal_workflow_failure(monkeypatch, capsys):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    checks = [
        mod.Check(
            "workflow:Launch Gate",
            "failed",
            "run 12 completed/failure https://example.test/run/12",
        )
    ]

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(
        mod,
        "run_checks",
        lambda args, target, required, **kwargs: checks,
    )
    monkeypatch.setattr(mod.time, "sleep", lambda seconds: (_ for _ in ()).throw(AssertionError("should not sleep")))

    rc = mod.main(["--sha", sha, "--wait", "--timeout", "600", "--poll", "30"])

    captured = capsys.readouterr()
    assert rc == 1
    assert "failed terminal checks" in captured.err


class _FakeClock:
    def __init__(self) -> None:
        self.now = 0.0

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


def test_wait_mode_retries_a_failed_poll(monkeypatch, capsys):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    clock = _FakeClock()
    polls = iter([RuntimeError("gh run list failed: dial tcp: i/o timeout"), [mod.Check("workflow:CI", "succeeded", "run 1")]])

    def flaky(args, target, required, **kwargs):
        result = next(polls)
        if isinstance(result, Exception):
            raise result
        return result

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(mod, "run_checks", flaky)
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(["--sha", sha, "--wait", "--timeout", "600", "--poll", "30"])

    assert rc == 0
    assert "poll 1 failed (1/10)" in capsys.readouterr().err


def test_wait_mode_gives_up_after_a_run_of_failed_polls(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    clock = _FakeClock()

    def down(args, target, required, **kwargs):
        raise RuntimeError("gh run list failed: HTTP 401")

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(mod, "run_checks", down)
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    with pytest.raises(RuntimeError, match="HTTP 401"):
        mod.main(["--sha", sha, "--wait", "--timeout", "7200", "--poll", "30"])
    assert clock.now == 30 * (mod.MAX_FAILED_POLLS - 1)


def test_without_wait_a_failed_poll_is_an_error(monkeypatch):
    mod = _load_module()
    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: "3b40315871558fe77984c90423851d0194337923")
    monkeypatch.setattr(mod, "run_checks", lambda *a, **k: (_ for _ in ()).throw(RuntimeError("gh down")))

    with pytest.raises(RuntimeError, match="gh down"):
        mod.main(["--sha", "3b40315871558fe77984c90423851d0194337923"])


def test_wait_mode_missing_workflow_fails_after_discovery_grace(monkeypatch, capsys):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    clock = _FakeClock()
    calls = 0

    def fake_checks(args, target, required, **kwargs):
        nonlocal calls
        calls += 1
        return [
            mod.Check(
                "workflow:Local Runtime Binary Release",
                "missing",
                "no exact-SHA run found",
                hint="dispatch it",
            )
        ]

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(mod, "run_checks", fake_checks)
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(
        [
            "--sha",
            sha,
            "--wait",
            "--timeout",
            "600",
            "--poll",
            "30",
            "--discovery-grace",
            "60",
        ]
    )

    captured = capsys.readouterr()
    assert rc == 1
    assert calls == 3
    assert clock.now == 60
    assert captured.err.count("Launch readiness pending") == 1
    assert "failed terminal checks" in captured.err
    assert "after workflow discovery grace" in captured.out


def test_wait_mode_accepts_workflow_appearing_before_grace(monkeypatch, capsys):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    clock = _FakeClock()
    sequences = [
        mod.Check("workflow:CI", "missing", "no exact-SHA run found"),
        mod.Check("workflow:CI", "pending", "run 12 queued/-"),
        mod.Check("workflow:CI", "succeeded", "run 12 completed/success"),
    ]

    def fake_checks(args, target, required, **kwargs):
        return [sequences.pop(0)]

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(mod, "run_checks", fake_checks)
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(
        [
            "--sha",
            sha,
            "--wait",
            "--timeout",
            "600",
            "--poll",
            "30",
            "--discovery-grace",
            "300",
        ]
    )

    captured = capsys.readouterr()
    assert rc == 0
    assert clock.now == 60
    assert captured.err.count("Launch readiness pending") == 2
    assert "workflow:CI=missing" in captured.err
    assert "workflow:CI=pending" in captured.err


def test_wait_mode_suppresses_unchanged_pending_output(monkeypatch, capsys):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    clock = _FakeClock()

    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: sha)
    monkeypatch.setattr(
        mod,
        "run_checks",
        lambda args, target, required, **kwargs: [mod.Check("workflow:CI", "pending", "run 12 in_progress/-")],
    )
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(["--sha", sha, "--wait", "--timeout", "5", "--poll", "1"])

    captured = capsys.readouterr()
    assert rc == 1
    assert clock.now == 5
    assert captured.err.count("Launch readiness pending") == 1


def test_run_checks_memoizes_successful_immutable_release_checks(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    calls = {"artifact": 0}
    args = SimpleNamespace(
        repo="cipher982/longhouse",
        skip_workflows=True,
        skip_live=True,
        skip_release=False,
        skip_runtime_artifacts=False,
    )

    monkeypatch.setattr(
        mod,
        "check_latest_release",
        lambda repo, target, tag=None: (
            mod.Check("release:latest", "succeeded", f"v0.1.30 commit={target}"),
            "v0.1.30",
        ),
    )
    monkeypatch.setattr(mod, "runtime_artifact_components", lambda: ("engine",))

    def artifact(root, tag, target, component):
        calls["artifact"] += 1
        return mod.Check(
            f"runtime-artifact:{component}",
            "succeeded",
            f"version=0.1.30 commit={target}",
        )

    monkeypatch.setattr(mod, "check_runtime_artifact", artifact)
    cache = {}

    first = mod.run_checks(args, sha, (), immutable_success_cache=cache)
    second = mod.run_checks(args, sha, (), immutable_success_cache=cache)

    assert first == second
    assert calls == {"artifact": 1}


def test_check_states_cover_machine_readable_contract():
    mod = _load_module()

    checks = [
        mod.Check("missing", "missing", "none"),
        mod.Check("pending", "pending", "queued"),
        mod.Check("succeeded", "succeeded", "done"),
        mod.Check("failed", "failed", "bad"),
    ]

    assert [check.state for check in checks] == ["missing", "pending", "succeeded", "failed"]


def test_asset_download_in_tempdir_uses_explicit_repository(monkeypatch, tmp_path):
    mod = _load_module()

    def download(args, *, cwd, check):
        assert cwd == tmp_path
        assert args[args.index("-R") + 1] == "owner/project"
        (cwd / "archive").write_bytes(b"fixture")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(mod, "run", download)
    assert mod._download_release_asset("owner/project", "v0.1.17", "archive", tmp_path) == tmp_path / "archive"


def test_runtime_artifact_check_requires_exact_identity(monkeypatch, tmp_path):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    asset = tmp_path / "longhouse-engine-linux-x64"
    asset.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
    asset.chmod(0o755)
    calls = []

    def fake_download(repo, tag, name, directory):
        assert repo == "owner/project"
        calls.append((tag, name))
        return asset

    monkeypatch.setattr(mod, "_download_release_asset", fake_download)
    monkeypatch.setattr(mod, "_engine_identity_from_binary", lambda path: {"version": "0.1.17", "commit": sha})

    check = mod.check_runtime_artifact("owner/project", "v0.1.17", sha, "engine")

    assert check.ok is True
    assert "version=0.1.17" in check.detail
    assert calls == [("v0.1.17", "longhouse-engine-linux-x64")]


def test_runtime_artifact_check_fails_on_missing_identity(monkeypatch):
    mod = _load_module()

    monkeypatch.setattr(
        mod,
        "_verify_release_asset_identity",
        lambda *args, **kwargs: (_ for _ in ()).throw(RuntimeError("missing build_identity")),
    )

    check = mod.check_runtime_artifact("owner/project", "v0.1.17", "3b403158", "engine")

    assert check.ok is False
    assert "missing build_identity" in check.detail


# --- coverage, not identity, on a busy main (v0.1.76, 2026-10-07) ----------------------------------------

CANDIDATE = "0bc8b44b55bb1da46204ce91201df462cff470a7"
NEWER = "e9e02b21b0000000000000000000000000000000"
UNRELATED = "f3ece996486b2b1d56325ce4cd62cf88197b9a48"


def _fake_gh(monkeypatch, mod, *, exact, main_runs=(), reruns=None):
    """Answers `gh run list --commit SHA` with `exact`, `gh run list --branch main` with `main_runs`,
    and records `gh run rerun`. Release runs come from `main_runs` too (they are listed by workflow, not by commit)."""

    def fake_run(cmd, **kwargs):
        if cmd[:3] == ["gh", "run", "rerun"]:
            if reruns is not None:
                reruns.append(cmd[3])
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        if "--branch" in cmd:
            workflow = cmd[cmd.index("--workflow") + 1]
            return SimpleNamespace(returncode=0, stdout=json.dumps([r for r in main_runs if r["workflow"] == workflow]), stderr="")
        return SimpleNamespace(returncode=0, stdout=json.dumps(exact), stderr="")

    monkeypatch.setattr(mod, "run", fake_run)
    monkeypatch.setattr(mod, "descends_from", lambda ancestor, commit: ancestor == CANDIDATE and commit == NEWER)


def _cancelled(workflow="CI", run_id=37650853995):
    return {
        "workflowName": workflow,
        "databaseId": run_id,
        "status": "completed",
        "conclusion": "cancelled",
        "headSha": CANDIDATE,
        "url": f"https://example.test/run/{run_id}",
    }


def test_a_superseded_run_is_covered_by_the_same_workflow_succeeding_on_a_descendant(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[_cancelled()],
        main_runs=[
            {"workflow": "CI", "databaseId": 2, "headSha": NEWER, "status": "completed", "conclusion": "success", "url": "u2"},
        ],
    )

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("CI",), accept_covering=True)

    assert check.ok
    assert "cancelled (superseded)" in check.detail and NEWER[:12] in check.detail


def test_a_superseded_run_waits_on_a_covering_run_still_in_progress(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[_cancelled()],
        main_runs=[
            {"workflow": "CI", "databaseId": 2, "headSha": NEWER, "status": "in_progress", "conclusion": None, "url": "u2"},
        ],
    )

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("CI",), accept_covering=True)

    assert check.state == "pending" and not check.terminal


def test_a_run_on_a_commit_that_does_not_contain_the_candidate_covers_nothing(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[_cancelled()],
        main_runs=[
            {"workflow": "CI", "databaseId": 2, "headSha": UNRELATED, "status": "completed", "conclusion": "success", "url": "u2"},
        ],
    )

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("CI",), accept_covering=True)

    assert check.terminal and check.rerun_id == "37650853995"


def test_a_genuine_failure_is_never_covered(monkeypatch):
    mod = _load_module()
    failed = {**_cancelled(), "conclusion": "failure"}
    _fake_gh(
        monkeypatch,
        mod,
        exact=[failed],
        main_runs=[
            {"workflow": "CI", "databaseId": 2, "headSha": NEWER, "status": "completed", "conclusion": "success", "url": "u2"},
        ],
    )

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("CI",), accept_covering=True)

    assert check.terminal and check.rerun_id is None


def test_without_accept_covering_a_cancelled_run_stays_a_failure(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[_cancelled()],
        main_runs=[
            {"workflow": "CI", "databaseId": 2, "headSha": NEWER, "status": "completed", "conclusion": "success", "url": "u2"},
        ],
    )

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("CI",))

    assert check.terminal and check.rerun_id is None


def _release(commit, run_id, status="completed", conclusion="success", head="e" * 40):
    """A Release run: started by CI completing, so its headSha is main's head and its title names the commit."""
    return {
        "workflow": "Release",
        "workflowName": "Release",
        "databaseId": run_id,
        "headSha": head,
        "displayTitle": f"Release {commit}",
        "status": status,
        "conclusion": conclusion,
        "url": f"d{run_id}",
    }


def test_a_release_run_is_matched_to_its_commit_by_title(monkeypatch):
    mod = _load_module()
    _fake_gh(monkeypatch, mod, exact=[], main_runs=[_release(CANDIDATE, 5), _release(UNRELATED, 6)])

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("Release",))

    assert check.ok and "run 5 " in check.detail
    [missing] = mod.check_workflows("cipher982/longhouse", NEWER, ("Release",))
    assert missing.state == "missing" and "gh workflow run release.yml" in missing.hint


def test_a_release_skipped_behind_a_superseded_ci_is_covered_by_a_descendants_release(monkeypatch):
    mod = _load_module()
    skipped = _release(CANDIDATE, 5, conclusion="skipped")
    _fake_gh(monkeypatch, mod, exact=[], main_runs=[_release(NEWER, 6), skipped])

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("Release",), accept_covering=True)

    assert check.ok and "skipped (superseded CI)" in check.detail and NEWER[:12] in check.detail


def test_a_release_skipped_behind_a_superseded_ci_waits_until_something_covers_it(monkeypatch):
    mod = _load_module()
    _fake_gh(monkeypatch, mod, exact=[], main_runs=[_release(CANDIDATE, 5, conclusion="skipped")])

    [check] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("Release",), accept_covering=True)
    assert check.state == "pending" and not check.terminal and check.rerun_id is None

    [strict] = mod.check_workflows("cipher982/longhouse", CANDIDATE, ("Release",))
    assert strict.terminal


def test_the_canary_may_serve_a_descendant_whose_own_release_passed(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[],
        main_runs=[_release(NEWER, 9)],
    )
    monkeypatch.setattr(mod, "fetch_json_url", lambda url: {"status": "ok", "build": {"commit": NEWER}})

    check = mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE, accept_covering=True, repo="r")

    assert check.ok and "serves descendant" in check.detail
    assert not mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE).ok  # identity without the flag


def test_the_canary_on_a_descendant_without_a_passed_release_or_on_an_unrelated_commit_is_pending(monkeypatch):
    mod = _load_module()
    _fake_gh(
        monkeypatch,
        mod,
        exact=[],
        main_runs=[_release(NEWER, 9, status="in_progress", conclusion=None)],
    )
    for served in (NEWER, UNRELATED):
        monkeypatch.setattr(mod, "fetch_json_url", lambda url, served=served: {"status": "ok", "build": {"commit": served}})
        check = mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE, accept_covering=True, repo="r")
        assert check.state == "pending"


def test_the_canary_may_serve_an_ancestor_with_the_same_runtime_once_the_candidates_release_passed(monkeypatch):
    # A candidate that changes no runtime input is never deployed; the canary keeps an equivalent ancestor.
    mod = _load_module()
    monkeypatch.setattr(mod, "fetch_json_url", lambda url: {"status": "ok", "build": {"commit": "a" * 40}})
    monkeypatch.setattr(mod, "descends_from", lambda ancestor, commit: ancestor == "a" * 40 and commit == CANDIDATE)
    passed = {"value": "https://example.test/release"}
    monkeypatch.setattr(mod, "release_passed", lambda repo, commit: passed["value"] if commit == CANDIDATE else None)
    changed = {"value": False}
    monkeypatch.setattr(mod, "runtime_changed", lambda base, head: changed["value"])

    check = mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE, accept_covering=True, repo="r")
    assert check.ok and "same runtime inputs" in check.detail
    assert not mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE).ok  # identity without the flag

    changed["value"] = True  # the runtime changed: only a deploy of it qualifies it
    assert mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE, accept_covering=True, repo="r").state == "pending"
    changed["value"], passed["value"] = False, None  # its own Release has not passed
    assert mod.check_live_surface("canary", "https://c.test/api/health", CANDIDATE, accept_covering=True, repo="r").state == "pending"


def test_wait_mode_reruns_an_uncovered_superseded_run_a_bounded_number_of_times(monkeypatch, capsys):
    mod = _load_module()
    reruns: list[str] = []
    _fake_gh(monkeypatch, mod, exact=[_cancelled()], reruns=reruns)  # stays cancelled, nothing covers it
    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: CANDIDATE)
    clock = _FakeClock()
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(
        [
            "--sha",
            CANDIDATE,
            "--required-workflow",
            "CI",
            "--skip-live",
            "--skip-release",
            "--skip-runtime-artifacts",
            "--accept-covering",
            "--redispatch-superseded",
            "2",
            "--wait",
            "--timeout",
            "7200",
            "--poll",
            "30",
        ]
    )

    err = capsys.readouterr().err
    assert reruns == ["37650853995", "37650853995"]
    assert "re-dispatched it for the exact SHA (2/2)" in err
    assert rc == 1 and "failed terminal checks" in err  # the third cancellation is terminal
    # Each rerun had its grace to register before the next one: not both back to back.
    assert clock.now >= 2 * mod.RERUN_REGISTER_GRACE_S
    assert clock.now < 7200


def test_wait_mode_passes_once_a_rerun_succeeds(monkeypatch, capsys):
    mod = _load_module()
    states = iter([_cancelled(), {**_cancelled(), "status": "queued", "conclusion": None}, {**_cancelled(), "conclusion": "success"}])
    current = {"run": next(states)}
    reruns: list[str] = []

    def fake_run(cmd, **kwargs):
        if cmd[:3] == ["gh", "run", "rerun"]:
            reruns.append(cmd[3])
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        if "--branch" in cmd:
            return SimpleNamespace(returncode=0, stdout="[]", stderr="")
        out = json.dumps([current["run"]])
        current["run"] = next(states, current["run"])
        return SimpleNamespace(returncode=0, stdout=out, stderr="")

    monkeypatch.setattr(mod, "run", fake_run)
    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: CANDIDATE)
    clock = _FakeClock()
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)

    rc = mod.main(
        [
            "--sha",
            CANDIDATE,
            "--required-workflow",
            "CI",
            "--skip-live",
            "--skip-release",
            "--skip-runtime-artifacts",
            "--accept-covering",
            "--redispatch-superseded",
            "2",
            "--wait",
            "--timeout",
            "7200",
            "--poll",
            "30",
        ]
    )

    assert rc == 0, capsys.readouterr().err
    assert reruns == ["37650853995"]


@pytest.mark.parametrize("no_machine", [True, False])
def test_wait_mode_reruns_jobs_github_never_ran_and_nothing_else(monkeypatch, capsys, no_machine):
    mod = _load_module()
    failed = {**_cancelled(), "conclusion": "failure", "attempt": 1}
    # The finished first attempt is still listed for a poll after the rerun; it must not spend a second one.
    states = iter(
        [
            failed,
            failed,
            {**failed, "status": "in_progress", "conclusion": None, "attempt": 2},
            {**failed, "conclusion": "success", "attempt": 2},
        ]
    )
    current = {"run": next(states)}
    reruns: list[list[str]] = []

    def fake_run(cmd, **kwargs):
        if cmd[:3] == ["gh", "run", "rerun"]:
            reruns.append(cmd[3:])
            return SimpleNamespace(returncode=0, stdout="", stderr="")
        if "--branch" in cmd:
            return SimpleNamespace(returncode=0, stdout="[]", stderr="")
        out = json.dumps([current["run"]])
        current["run"] = next(states, current["run"])
        return SimpleNamespace(returncode=0, stdout=out, stderr="")

    monkeypatch.setattr(mod, "run", fake_run)
    monkeypatch.setattr(mod, "runner_shortage", lambda run_id, attempt: no_machine)
    monkeypatch.setattr(mod, "resolve_sha", lambda root, rev: CANDIDATE)
    clock = _FakeClock()
    monkeypatch.setattr(mod.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(mod.time, "sleep", clock.sleep)
    skip = ["--skip-live", "--skip-release", "--skip-runtime-artifacts"]
    wait = ["--wait", "--timeout", "7200", "--poll", "30"]
    rc = mod.main(["--sha", CANDIDATE, "--repo", "r/x", "--required-workflow", "CI", *skip, "--redispatch-superseded", "2", *wait])

    if no_machine:
        assert rc == 0, capsys.readouterr().err
        assert reruns == [["37650853995", "-R", "r/x", "--failed"]]
    else:
        assert rc == 1 and reruns == []


def test_release_tag_checks_the_named_prerelease_not_latest(monkeypatch):
    """A release is a prerelease until Promote Machine Release makes it latest; Cut Release names its tag."""
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    asked = []

    def fake_run(cmd, *a, **k):
        asked.append(cmd)
        out = json.dumps({"tagName": "v9.9.9"}) if cmd[:3] == ["gh", "release", "view"] else sha + "\n"
        return SimpleNamespace(stdout=out)

    monkeypatch.setattr(mod, "run", fake_run)
    check, tag = mod.check_latest_release("cipher982/longhouse", sha, "v0.1.96")
    assert tag == "v0.1.96" and check.state == "succeeded"
    assert not any(cmd[:3] == ["gh", "release", "view"] for cmd in asked)
    _, latest = mod.check_latest_release("cipher982/longhouse", sha)
    assert latest == "v9.9.9"


def test_run_checks_forwards_a_named_release_tag_to_every_release_check(monkeypatch):
    mod = _load_module()
    sha = "3b40315871558fe77984c90423851d0194337923"
    seen = {}
    ok = lambda name: mod.Check(name, "succeeded", "ok")  # noqa: E731
    monkeypatch.setattr(mod, "check_latest_release", lambda repo, target, tag=None: (ok("release:latest"), tag))
    monkeypatch.setattr(mod, "runtime_artifact_components", lambda: ["engine"])
    monkeypatch.setattr(
        mod, "check_runtime_artifact", lambda root, tag, target, component: seen.setdefault("artifact", tag) and ok("artifact")
    )
    args = SimpleNamespace(
        repo="r/x",
        skip_workflows=True,
        skip_live=True,
        skip_release=False,
        skip_runtime_artifacts=False,
        release_tag="v0.1.96",
    )
    mod.run_checks(args, sha, ())
    assert seen == {"artifact": "v0.1.96"}
    seen.clear()
    mod.run_checks(SimpleNamespace(**{**vars(args), "skip_release": True}), sha, ())
    assert seen == {"artifact": "v0.1.96"}
