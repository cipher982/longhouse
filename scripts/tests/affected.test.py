#!/usr/bin/env python3
"""Focused, local-only tests for scripts/ci/affected.py."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
from pathlib import Path
from threading import Barrier, Event
from typing import Any
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("affected", ROOT / "scripts" / "ci" / "affected.py")
assert SPEC and SPEC.loader
affected = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = affected
SPEC.loader.exec_module(affected)


sys.path.insert(0, str(ROOT / "scripts/ci"))
import ship_precheck as precheck
import ship_precheck_tests as guest

FILTERS = affected._load_filters(ROOT / ".github" / "path-filters.yml")


def git(repo: Path, *args: str, check: bool = True) -> str:
    result = subprocess.run(["git", *args], cwd=repo, text=True, capture_output=True, check=False)
    if check and result.returncode:
        raise AssertionError(f"git {' '.join(args)} failed: {result.stderr}")
    return result.stdout.strip()


def resolve(*paths: str) -> dict[str, Any]:
    return affected.resolve(FILTERS, {"synthetic": list(paths)})


def test_web_styling_does_not_select_backend_or_engine() -> None:
    result = resolve("web/src/components/Panel.css")
    assert "backend" not in result["categories"]
    assert "engine" not in result["categories"]
    assert "frontend" in result["categories"]
    assert "ubuntu-24.04-arm" in result["lanes"]


def test_shared_manifest_selects_every_relevant_filter() -> None:
    result = resolve("server/zerg/config/managed_provider_contracts.json")
    for category in ("backend", "e2e", "runtime_image"):
        assert category in result["categories"], (category, result)
    assert {row["command"] for row in result["commands"]} >= {
        "make test",
        "make test-e2e",
    }


def test_engine_manifest_copy_selects_the_engine() -> None:
    # The engine embeds its own digest-free copy; the server manifest's source
    # digests churn on every adapter edit and no longer rebuild the engine.
    assert "engine" not in resolve("server/zerg/config/managed_provider_contracts.json")["categories"]
    result = resolve("engine/src/managed_provider_contracts.generated.json")
    assert "engine" in result["categories"], result
    assert "make test-engine" in {row["command"] for row in result["commands"]}


def test_release_version_bump_does_not_select_the_ios_lane() -> None:
    # `make release` edits Version.xcconfig alone under ios/; the iOS lane is the
    # slowest CI job and a version string proves nothing to it. Any other iOS
    # path still selects it.
    bump = resolve("ios/XcodeHarness/Configs/Version.xcconfig")
    assert "ios" not in bump["categories"], bump
    other = resolve("ios/XcodeHarness/Configs/Version.xcconfig", "ios/XcodeHarness/Sources/App.swift")
    assert "ios" in other["categories"], other
    assert "ios" in resolve("ios/XcodeHarness/project.yml")["categories"]


def test_a_makefile_edit_selects_ios_only_through_the_ios_gate_file() -> None:
    # ios/ios.mk owns the iOS merge gate's schemes and targets; the Makefile only
    # includes it, so an edit elsewhere in the Makefile runs no iOS tests.
    assert "ios" not in resolve("Makefile")["categories"]
    assert "ios" in resolve("ios/ios.mk")["categories"]
    assert "ios" in resolve("scripts/qa/native-test-bootstrap.py")["categories"]


def test_a_change_to_the_test_guest_runs_every_lane_inside_it() -> None:
    # Else a broken image, entrypoint, mount or recipe skips the jobs it breaks and reports green.
    for path in ("Makefile", "docker/test.dockerfile", "scripts/qa/test-isolation.py", "scripts/qa/test-container-entry.py", "scripts/qa/test_boundary.py"):
        lanes = {"backend", "frontend", "engine", "runtime_host", "e2e", "ui_sweep", "session_replay"}
        assert lanes <= set(resolve(path)["categories"]), path


def test_exclusion_only_filters_are_rejected() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-filters-") as raw:
        path = Path(raw) / "filters.yml"
        path.write_text("ios:\n  - '!ios/x'\n", encoding="utf-8")
        try:
            affected._load_filters(path)
        except affected.ResolverError as exc:
            assert "only exclusions" in str(exc)
        else:
            raise AssertionError("an exclusion-only filter must be rejected")


def test_dirty_and_nonignored_untracked_paths_are_collected() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-git-") as raw:
        repo = Path(raw)
        git(repo, "init", "-q")
        git(repo, "config", "user.email", "affected@example.invalid")
        git(repo, "config", "user.name", "affected-test")
        (repo / "web").mkdir()
        (repo / "server").mkdir()
        (repo / ".gitignore").write_text("ignored.txt\n", encoding="utf-8")
        (repo / "web" / "base.css").write_text("base\n", encoding="utf-8")
        (repo / "server" / "base.py").write_text("base\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "initial")
        base = git(repo, "rev-parse", "HEAD")

        (repo / "server" / "staged.py").write_text("staged\n", encoding="utf-8")
        git(repo, "add", "server/staged.py")
        (repo / "web" / "base.css").write_text("unstaged\n", encoding="utf-8")
        (repo / "runner.txt").write_text("untracked\n", encoding="utf-8")
        (repo / "ignored.txt").write_text("ignored\n", encoding="utf-8")

        default = affected.collect_paths(repo, base, "HEAD")
        assert default["committed"] == [] and default["staged"] == [] and default["unstaged"] == []
        assert default["untracked"] == [], "another session's dirty files must not count toward a push"
        sources = affected.collect_paths(repo, base, "HEAD", include_dirty=True)
        assert sources["staged"] == ["server/staged.py"]
        assert sources["unstaged"] == ["web/base.css"]
        assert sources["untracked"] == ["runner.txt"]
        assert "ignored.txt" not in sources["untracked"]
        result = affected.resolve(FILTERS, sources)
        assert "backend" in result["categories"]
        assert "frontend" in result["categories"]


def test_unknown_path_gets_conservative_lane() -> None:
    result = resolve("totally-new-surface/file.dat")
    assert result["unknown_paths"] == ["totally-new-surface/file.dat"]
    assert result["lanes"] == ["ubuntu-24.04-arm"]
    assert result["commands"] == []


def test_run_refuses_unmatched_paths() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-run-") as raw:
        repo = Path(raw)
        git(repo, "init", "-q")
        git(repo, "config", "user.email", "affected@example.invalid")
        git(repo, "config", "user.name", "affected-test")
        (repo / "tracked.txt").write_text("tracked\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "initial")
        base = git(repo, "rev-parse", "HEAD")
        (repo / "README.local").write_text("unmatched\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "unmatched")
        result = subprocess.run(
            [
                sys.executable,
                str(ROOT / "scripts/ci/affected.py"),
                "--repo",
                str(repo),
                "--filters",
                str(ROOT / ".github/path-filters.yml"),
                "--base",
                base,
                "--head",
                "HEAD",
                "--run",
            ],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        assert result.returncode == 2
        assert "unmatched paths" in result.stderr
        assert result.stdout == ""


def test_missing_base_fails_closed() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-empty-") as raw:
        repo = Path(raw)
        git(repo, "init", "-q")
        try:
            affected.collect_paths(repo, "refs/heads/absent", "HEAD")
        except affected.ResolverError as exc:
            assert "BASE" in str(exc)
        else:
            raise AssertionError("missing BASE unexpectedly resolved")


def test_unknown_filter_pattern_fails_closed() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-filters-") as raw:
        path = Path(raw) / "filters.yml"
        path.write_text("frontend:\n  - '[!a].ts'\n", encoding="utf-8")
        try:
            affected._load_filters(path)
        except affected.ResolverError as exc:
            assert "unsupported pattern" in str(exc)
        else:
            raise AssertionError("unsupported filter pattern unexpectedly accepted")


def test_cli_json_is_machine_readable() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-cli-") as raw:
        repo = Path(raw)
        git(repo, "init", "-q")
        git(repo, "config", "user.email", "affected@example.invalid")
        git(repo, "config", "user.name", "affected-test")
        (repo / "web").mkdir()
        (repo / "web" / "style.css").write_text("a{}\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "initial")
        base = git(repo, "rev-parse", "HEAD")
        (repo / "web" / "new-style.css").write_text("a{}\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "style")
        (repo / "server").mkdir()
        (repo / "server" / "dirty.py").write_text("x\n", encoding="utf-8")  # uncommitted: not part of a push
        result = subprocess.run(
            [
                sys.executable,
                str(ROOT / "scripts/ci/affected.py"),
                "--repo",
                str(repo),
                "--filters",
                str(ROOT / ".github/path-filters.yml"),
                "--base",
                base,
                "--head",
                "HEAD",
                "--json",
            ],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        assert result.returncode == 0, result.stderr
        payload = json.loads(result.stdout)
        assert payload["files"] == ["web/new-style.css"], payload
        assert "backend" not in payload["categories"]
        assert "frontend" in payload["categories"]
        human = subprocess.run(
            [argument for argument in result.args if argument != "--json"],
            cwd=ROOT,
            text=True,
            capture_output=True,
            check=False,
        )
        assert human.returncode == 0, human.stderr
        assert "Affected files (1;" in human.stdout
        assert "web/new-style.css" in human.stdout
        assert "CI lanes: " in human.stdout
        assert "ubuntu-24.04-arm" in human.stdout


def test_diff_is_against_the_merge_base_not_the_moving_base() -> None:
    with tempfile.TemporaryDirectory(prefix="affected-mb-") as raw:
        repo = Path(raw)
        git(repo, "init", "-q", "-b", "main")
        git(repo, "config", "user.email", "affected@example.invalid")
        git(repo, "config", "user.name", "affected-test")
        (repo / "a.txt").write_text("a\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "base")
        git(repo, "checkout", "-q", "-b", "topic")
        (repo / "web").mkdir()
        (repo / "web" / "mine.css").write_text("a{}\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "mine")
        git(repo, "checkout", "-q", "main")
        (repo / "server").mkdir()
        (repo / "server" / "theirs.py").write_text("x\n", encoding="utf-8")
        git(repo, "add", ".")
        git(repo, "commit", "-qm", "theirs landed meanwhile")
        sources = affected.collect_paths(repo, "main", "topic")
        assert sources["committed"] == ["web/mine.css"], sources


def lane_names(*paths: str) -> list[str]:
    result = affected.resolve(FILTERS, {"committed": list(paths)})
    plan = affected.gate_plan(ROOT, result)
    return [lane["name"] for lane in plan["lanes"]]


def test_gate_adds_the_lanes_ci_runs_for_each_path() -> None:
    engine = lane_names("engine/src/main.rs")
    for name in ("rustfmt", "validate", "engine-to-host", "engine"):
        assert name in engine, (name, engine)
    # a docs-only change still runs the unconditional CI lanes
    assert lane_names("docs/x.md") == ["validate"]
    assert "frontend" in lane_names("web/src/a.ts")
    host = lane_names("runtime-host/crates/longhouse-runtime/src/main.rs")
    for name in ("runtime-host", "engine-to-host"):
        assert name in host, (name, host)
    assert "engine-to-host" not in lane_names("ios/Sources/a.swift")


def test_gate_runs_a_terminal_truth_lane_for_its_paths() -> None:
    names = lane_names("server/zerg/qa/scripted_model_profiles.py")
    assert "terminal-truth-selfcheck" in names, names
    assert "terminal-truth-selfcheck" not in lane_names("web/src/a.ts")
    assert "terminal-truth-selfcheck" in lane_names("scripts/ci/terminal_truth_providers.py")


def test_gate_with_nothing_committed_has_no_lanes() -> None:
    result = affected.resolve(FILTERS, {"committed": []})
    assert affected.gate_plan(ROOT, result)["lanes"] == []


def test_ship_precheck_selects_one_guest_for_parser_web_and_backend() -> None:
    fixture = "tests/fixtures/transcript-payload/continuity.json"
    assert precheck.transcript_suites(ROOT, [fixture]) == ["normalizer", "web"]
    assert precheck.transcript_suites(ROOT, ["scripts/ci/ship_precheck_tests.py"]) == ["normalizer", "web", "catalog"]
    assert precheck.transcript_suites(ROOT, ["web/src/embeds/ios-transcript/projection.ts"]) == ["web"]
    assert not precheck.transcript_suites(ROOT, ["docs/notes.md"])
    host_files = ["runtime-host/crates/longhouse-catalogd/src/store_raw_commit.rs",
                  "runtime-host/crates/longhouse-catalog-core/src/transcript/input_rows.rs"]
    assert all(precheck.transcript_suites(ROOT, [path]) == ["catalog"] for path in host_files)
    host = dict(precheck.build_checks(ROOT, host_files, True, "base", "head"))
    status, detail = host["runtime host continuity"]()
    assert status == "skip" and "Core E2E" in detail
    backend = "server/tests_lite/test_answer_markers.py"
    with patch.object(precheck, "focused_checks") as command:
        checks = precheck.build_checks(ROOT, [fixture, backend], True, "base", "head")
        focused = [fn for name, fn in checks if name.startswith("focused tests")]
        assert len(focused) == 1
        focused[0]()
        command.assert_called_once_with(ROOT, ["normalizer", "web"], [backend])


def test_ship_precheck_rejects_missing_golden_ids_even_on_deletion() -> None:
    with tempfile.TemporaryDirectory() as tmp:
        tree = Path(tmp)
        fixture = tree / "engine/tests/fixtures/golden/codex/rollout-spawn.jsonl"
        fixture.parent.mkdir(parents=True)
        fixture.write_text("{}")
        ids = "engine/tests/fixtures/row_ids/codex/rollout-spawn.jsonl.ids.json"
        checks = dict(precheck.build_checks(tree, [ids], False, "base", "head"))
        status, reason = checks["golden transcript row IDs"]()
        assert status == "FAIL" and ids in reason
        (tree / ids).parent.mkdir(parents=True)
        (tree / ids).write_text("{}")
        assert checks["golden transcript row IDs"]()[0] == "ok"


def test_ship_precheck_runs_the_fast_tests_before_rust_and_stops_on_failure() -> None:
    selected = ["normalizer", "web", "server/tests_lite/test_answer_markers.py"]
    calls = []
    with patch.object(guest, "web", lambda *_: calls.append("web")), patch.object(
        guest, "backend", lambda *_: calls.append("backend")
    ), patch.object(guest, "normalizer", lambda *_: calls.append("normalizer")):
        guest.run_selected(ROOT, selected)
        assert calls == ["web", "backend", "normalizer"]
        with patch.object(guest, "web", side_effect=SystemExit("failed")), patch("builtins.print") as emit:
            try:
                guest.run_selected(ROOT, selected)
            except SystemExit:
                emit.assert_called_once_with("focused tests failed: failed", flush=True)
            else:
                raise AssertionError("web failure was swallowed")
        assert calls == ["web", "backend", "normalizer"]


def test_mixed_catalog_check_overlaps_web_and_propagates_failure() -> None:
    both_started = Barrier(2, timeout=5)
    reported = Event()
    observed = []

    def slow_web(*_args) -> None:
        both_started.wait()
        observed.append(reported.wait(timeout=5))

    def broken_catalog() -> None:
        both_started.wait()
        raise SystemExit("catalog failed")

    with patch.object(guest, "web", slow_web), patch.object(guest, "catalog", broken_catalog), patch(
        "builtins.print", side_effect=lambda *_args, **_kwargs: reported.set()
    ) as emit, patch.object(guest, "normalizer") as parser:
        try:
            guest.run_selected(ROOT, ["web", "catalog", "normalizer"])
        except SystemExit as exc:
            assert str(exc) == "catalog failed"
            emit.assert_called_once_with("focused tests failed: catalog failed", flush=True)
            parser.assert_not_called()
            assert observed == [True], "failure must reach the host before the slower worker finishes"
        else:
            raise AssertionError("catalog failure was swallowed")


def test_ship_precheck_recovers_the_failure_printed_during_timeout_cleanup() -> None:
    with patch.dict(precheck.os.environ, {"LONGHOUSE_TEST_REMOTE": "1", "CI": ""}), patch.object(
        precheck.subprocess, "Popen"
    ) as popen, patch.object(precheck.os, "killpg"):
        child = popen.return_value.__enter__.return_value
        child.communicate.side_effect = [subprocess.TimeoutExpired("test", 1), ("focused tests failed", None)]
        assert precheck.focused_checks(ROOT, ["web"], [])[0] == "FAIL"


def test_ship_precheck_does_not_report_incomplete_runs_as_passed() -> None:
    verdict = precheck.focused_result
    assert verdict(0, "focused tests complete")[0] == "ok"
    assert verdict(0, "")[0] == "FAIL"
    assert verdict(0, "deferred: native tests\nfocused tests complete")[0] == "skip"
    assert verdict(75, "worker busy")[0] == "skip"
    assert verdict(124, "timeout")[0] == "skip"
    assert verdict(124, "focused tests failed")[0] == "FAIL"
    assert verdict(1, "some failure")[0] == "FAIL"


if __name__ == "__main__":
    tests = [value for name, value in globals().items() if name.startswith("test_") and callable(value)]
    for test in tests:
        test()
    print(f"affected resolver tests passed ({len(tests)} scenarios)")
