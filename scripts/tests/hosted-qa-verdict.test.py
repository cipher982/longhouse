#!/usr/bin/env python3
"""Hosted Live QA stands down when the canary server is deployed to mid-run, and only then."""

from __future__ import annotations

import contextlib
import importlib.util
import io
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("hosted_qa_verdict", ROOT / "scripts" / "qa" / "hosted-qa-verdict.py")
assert SPEC and SPEC.loader
verdict = importlib.util.module_from_spec(SPEC)
sys.modules["hosted_qa_verdict"] = verdict
SPEC.loader.exec_module(verdict)

SHA, NEWER = "a" * 40, "b" * 40
STARTED = "2026-12-24T17:35:10Z"
GREEN = {"qa_live": "success", "hosted_shipper_bench": "success", "cohort_journey": "success"}


def health(commit: str, *, dirty: bool = False) -> dict:
    return {"build": {"commit": commit, "dirty": dirty}}


def deployment(started: str | None, finished: str | None, status: str = "succeeded") -> dict:
    return {"id": 7, "source_sha": NEWER, "status": status, "started_at": started, "finished_at": finished}


def unreadable() -> list[dict]:
    raise OSError("control plane unreachable")


def run(served: dict | None = health(SHA), rows=(), **steps: str):
    return verdict.decide(
        expected_sha=SHA, started_at=verdict.parse_ts(STARTED), step_outcomes={**GREEN, **steps}, health=served,
        deployments=rows if callable(rows) else lambda: list(rows),
    )


class VerdictTests(unittest.TestCase):
    def test_a_green_run_on_the_verified_commit_passes_without_asking_the_control_plane(self) -> None:
        self.assertEqual(run(rows=unreadable).verdict, "passed")

    def test_a_canary_that_serves_another_commit_was_superseded(self) -> None:
        self.assertEqual(run(health(NEWER), rows=unreadable).verdict, "superseded")
        self.assertEqual(run(health(NEWER), rows=unreadable, cohort_journey="failure").verdict, "superseded")

    def test_a_step_that_failed_while_the_server_was_deployed_to_is_no_verdict_on_the_commit(self) -> None:
        inside = deployment("2026-12-24T17:38:00", "2026-12-24T17:38:40")
        for row in (inside, {**inside, "status": "rolled_back"}, deployment("2026-12-24T17:40:00", None, "running")):
            result = run(rows=[row], hosted_shipper_bench="failure")
            self.assertEqual((result.verdict, result.failed_steps), ("superseded", ["hosted_shipper_bench"]))
            self.assertEqual(run(None, rows=[row]).verdict, "superseded")

    def test_a_deployment_that_did_not_touch_the_server_during_the_run_excuses_nothing(self) -> None:
        for row in (
            deployment("2026-12-24T17:33:00", "2026-12-24T17:34:00"),  # the release's own, before QA started
            deployment(None, None, "queued"),
            deployment(None, "2026-12-24T17:38:00", "superseded"),
            deployment("2026-12-24T17:38:00", "2026-12-24T17:38:01", "failed"),  # refused before anything changed
        ):
            self.assertEqual(run(rows=[row], qa_live="failure").verdict, "failed", row)

    def test_missing_evidence_is_never_a_supersession(self) -> None:
        result = run(rows=unreadable, qa_live="failure")
        self.assertEqual(result.verdict, "failed")
        self.assertIn("could not be read", result.reason)
        self.assertEqual(run(None).verdict, "failed")

    def test_qa_that_never_ran_a_cancelled_step_and_a_dirty_build_fail(self) -> None:
        self.assertEqual(run(qa_live="skipped").failed_steps, ["qa_live (did not run)"])
        self.assertEqual(run(cohort_journey="cancelled").verdict, "failed")
        self.assertEqual(run(health(SHA, dirty=True)).verdict, "failed")

    def test_a_check_that_never_touches_the_canary_is_never_excused(self) -> None:
        self.assertEqual(run(health(NEWER), cohort_contracts="failure").verdict, "failed")


class CommandLineTests(unittest.TestCase):
    def test_the_verdict_is_the_exit_code_and_the_step_output(self) -> None:
        inside = [deployment("2026-12-24T17:38:00", "2026-12-24T17:38:40")]
        for rows, step, code, expected in (([], "success", 0, "passed"), (inside, "failure", 0, "superseded"), ([], "failure", 1, "failed")):
            with tempfile.TemporaryDirectory() as tmp, \
                 mock.patch.dict(os.environ, {"GITHUB_OUTPUT": f"{tmp}/output", "GITHUB_STEP_SUMMARY": f"{tmp}/summary"}), \
                 mock.patch.object(verdict, "read_health", return_value=health(SHA)), \
                 mock.patch.object(verdict, "read_deployments", return_value=rows), \
                 contextlib.redirect_stdout(io.StringIO()):  # it prints GitHub annotations
                got = verdict.main(["--expected-sha", SHA, "--started-at", STARTED, "--subdomain", "rh-1", "--step", f"qa_live={step}"])
                self.assertEqual((got, Path(tmp, "output").read_text()), (code, f"verdict={expected}\n"))


if __name__ == "__main__":
    unittest.main()
