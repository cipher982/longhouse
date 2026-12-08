#!/usr/bin/env python3
"""A pull request never runs a job on a self-hosted runner from a workflow in this repository.

A workflow that a pull request event can start (pull_request, pull_request_target and the review and comment
events) may only have jobs on GitHub's hosted images: no self-hosted label, no label from a matrix or an
expression, and no reusable workflow call. The self-hosted lanes run on push, schedule and dispatch only.

An `if:` guard on the fork's head repository is not enough: a pull request runs the workflow files of its own
head, so a fork can delete the guard. For the same reason this test cannot stop a fork from adding a workflow of
its own; the self-hosted runners refuse a fork's pull request jobs themselves (a job-started hook in the runner
configuration, outside this repository).
"""

from __future__ import annotations

import re
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
HOSTED = re.compile(r"^(ubuntu|macos|windows)-[\w.-]+$")
PULL_REQUEST_EVENTS = {
    "pull_request",
    "pull_request_target",
    "pull_request_review",
    "pull_request_review_comment",
    "issue_comment",
}


def triggers(workflow: dict) -> set[str]:
    # YAML 1.1 reads a bare `on` key as True.
    on = workflow.get("on", workflow.get(True))
    if isinstance(on, str):
        return {on}
    return set(on or ())


def self_hosted(job: dict) -> bool:
    if "uses" in job:
        return True  # A reusable workflow's jobs run in this event's context.
    labels = job.get("runs-on")
    labels = labels if isinstance(labels, list) else [labels]
    return not all(isinstance(label, str) and HOSTED.match(label) for label in labels)


def problems(root: Path) -> list[str]:
    found = []
    for path in sorted((root / ".github/workflows").glob("*.y*ml")):
        workflow = yaml.safe_load(path.read_text()) or {}
        events = sorted(triggers(workflow) & PULL_REQUEST_EVENTS)
        if not events:
            continue
        for name, job in (workflow.get("jobs") or {}).items():
            if self_hosted(job):
                found.append(f"{path.name}: {name}: a {events[0]} event can start it on a self-hosted runner")
    return found


def tree(workflow: str) -> Path:
    root = Path(tempfile.mkdtemp())
    (root / ".github/workflows").mkdir(parents=True)
    (root / ".github/workflows/ci.yml").write_text(workflow)
    return root


def job(runs_on: str = "ci-fast", on: str = "pull_request", condition: str | None = None) -> str:
    lines = [f"on: {on}", "jobs:", "  a:", f"    runs-on: {runs_on}"]
    if condition is not None:
        lines.append(f'    if: "{condition}"')
    return "\n".join(lines + ["    steps:", "      - run: echo hi", ""])


class ForkGuardTest(unittest.TestCase):
    def test_this_repository_keeps_pull_requests_off_self_hosted_runners(self):
        self.assertEqual(problems(ROOT), [])

    def test_the_self_hosted_lanes_are_inspected_and_have_no_pull_request_trigger(self):
        # A parser that stopped finding these jobs would pass everything above.
        for name in ("contract-first-ci.yml", "launch-gate.yml"):
            workflow = yaml.safe_load((ROOT / ".github/workflows" / name).read_text())
            self.assertTrue(any(self_hosted(j) for j in workflow["jobs"].values()), name)
            self.assertFalse(triggers(workflow) & PULL_REQUEST_EVENTS, name)

    def test_the_pull_request_workflow_runs_hosted_only(self):
        workflow = yaml.safe_load((ROOT / ".github/workflows/pull-request.yml").read_text())
        self.assertIn("pull_request", triggers(workflow))
        self.assertFalse(any(self_hosted(j) for j in workflow["jobs"].values()))

    def test_a_self_hosted_job_fails_whatever_its_guard(self):
        self.assertEqual(len(problems(tree(job()))), 1)
        self.assertEqual(len(problems(tree(job(runs_on="${{ matrix.os }}")))), 1)
        self.assertEqual(len(problems(tree(job(on="[push, pull_request]")))), 1)
        guard = "github.event.pull_request.head.repo.full_name == github.repository"
        self.assertEqual(len(problems(tree(job(condition=f"${{{{ {guard} }}}}")))), 1)
        for event in ("pull_request_target", "pull_request_review", "issue_comment"):
            self.assertEqual(len(problems(tree(job(on=event)))), 1, event)

    def test_hosted_runners_and_events_without_pull_requests_pass(self):
        self.assertEqual(problems(tree(job(runs_on="ubuntu-latest"))), [])
        self.assertEqual(problems(tree(job(on="push"))), [])
        self.assertEqual(problems(tree(job(on="[push, workflow_dispatch, schedule]"))), [])

    def test_a_reusable_workflow_call_fails(self):
        call = "on: pull_request\njobs:\n  a:\n    uses: ./.github/workflows/other.yml\n"
        self.assertEqual(len(problems(tree(call))), 1)


if __name__ == "__main__":
    unittest.main()
