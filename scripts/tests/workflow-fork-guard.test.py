#!/usr/bin/env python3
"""A pull request from a fork never runs a job on a self-hosted runner.

In a workflow a pull request can start, every job that runs on a self-hosted runner (any label but
GitHub's hosted images, including a label from a matrix or an expression) or calls a reusable workflow
must have an `if:` whose top-level `&&` terms include the same-repo guard below, or a test that the
event is something other than a pull request (`github.event_name == 'workflow_dispatch'`).
Composite actions in .github/actions run inside the job that calls them, so that job's guard covers them.
"""

from __future__ import annotations

import re
import tempfile
import unittest
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
GUARD = "github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository"
HOSTED = re.compile(r"^(ubuntu|macos|windows)-[\w.-]+$")
EVENT_TEST = re.compile(r"^github\.event_name=='([a-z_]+)'$")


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


def split_top_level(expr: str, op: str) -> list[str]:
    parts, depth, quoted, start, i = [], 0, False, 0, 0
    while i < len(expr):
        char = expr[i]
        if char == "'":
            quoted = not quoted
        elif not quoted and char == "(":
            depth += 1
        elif not quoted and char == ")":
            depth -= 1
        elif not quoted and depth == 0 and expr.startswith(op, i):
            parts.append(expr[start:i])
            start = i + len(op)
            i = start
            continue
        i += 1
    return parts + [expr[start:]]


def enclosed(expr: str) -> bool:
    """True when the parenthesis that opens the expression is the one that closes it."""
    depth, quoted = 0, False
    for i, char in enumerate(expr):
        if char == "'":
            quoted = not quoted
        elif not quoted and char == "(":
            depth += 1
        elif not quoted and char == ")":
            depth -= 1
            if depth == 0:
                return i == len(expr) - 1
    return False


def unwrap(expr: str) -> str:
    """Whitespace dropped and redundant outer parentheses removed, for comparison only."""
    expr = re.sub(r"\s+", "", expr)
    while expr.startswith("(") and enclosed(expr):
        expr = expr[1:-1]
    return expr


def guarded(condition: object) -> bool:
    if not isinstance(condition, str):
        return False
    expr = unwrap(re.sub(r"^\s*\$\{\{(.*)\}\}\s*$", r"\1", condition, flags=re.S))
    if expr == unwrap(GUARD):
        return True
    if len(split_top_level(expr, "||")) > 1:
        return False
    for term in map(unwrap, split_top_level(expr, "&&")):
        if term == unwrap(GUARD):
            return True
        event = EVENT_TEST.match(term)
        if event and not event.group(1).startswith("pull_request"):
            return True
    return False


def problems(root: Path) -> list[str]:
    found = []
    for path in sorted((root / ".github/workflows").glob("*.y*ml")):
        workflow = yaml.safe_load(path.read_text()) or {}
        on = triggers(workflow)
        if not on & {"pull_request", "pull_request_target"}:
            continue
        for name, job in (workflow.get("jobs") or {}).items():
            if not self_hosted(job):
                continue
            if "pull_request_target" in on:
                found.append(f"{path.name}: {name}: pull_request_target must not reach a self-hosted runner")
            elif not guarded(job.get("if")):
                found.append(f"{path.name}: {name}: runs on a self-hosted runner; start its `if:` with ({GUARD}) &&")
    return found


def tree(workflow: str) -> Path:
    root = Path(tempfile.mkdtemp())
    (root / ".github/workflows").mkdir(parents=True)
    (root / ".github/workflows/ci.yml").write_text(workflow)
    return root


def job(condition: str | None = None, runs_on: str = "ci-fast", on: str = "pull_request") -> str:
    lines = [f"on: {on}", "jobs:", "  a:", f"    runs-on: {runs_on}"]
    if condition is not None:
        lines.append(f'    if: "{condition}"')
    return "\n".join(lines + ["    steps:", "      - run: echo hi", ""])


class ForkGuardTest(unittest.TestCase):
    def test_this_repository_keeps_forks_off_self_hosted_runners(self):
        self.assertEqual(problems(ROOT), [])

    def test_the_known_pull_request_jobs_are_inspected(self):
        # A parser that stopped finding these jobs would pass everything above.
        ci = yaml.safe_load((ROOT / ".github/workflows/contract-first-ci.yml").read_text())
        self.assertIn("pull_request", triggers(ci))
        self.assertTrue(self_hosted(ci["jobs"]["ios-tests"]))
        self.assertTrue(guarded(ci["jobs"]["ios-tests"]["if"]))

    def test_an_unguarded_self_hosted_job_fails(self):
        self.assertEqual(len(problems(tree(job()))), 1)
        self.assertEqual(len(problems(tree(job(runs_on="${{ matrix.os }}")))), 1)
        self.assertEqual(len(problems(tree(job(on="[push, pull_request]")))), 1)
        self.assertEqual(len(problems(tree(job("${{ !cancelled() }}")))), 1)

    def test_the_guard_passes_alone_or_and_ed(self):
        self.assertEqual(problems(tree(job(f"${{{{ {GUARD} }}}}"))), [])
        self.assertEqual(problems(tree(job(f"${{{{ ({GUARD}) && !cancelled() && (a || b) }}}}"))), [])

    def test_the_guard_or_ed_with_anything_fails(self):
        self.assertEqual(len(problems(tree(job(f"${{{{ ({GUARD}) || always() }}}}")))), 1)
        self.assertEqual(len(problems(tree(job(f"${{{{ a && ({GUARD}) || b }}}}")))), 1)

    def test_a_job_for_another_event_only_passes(self):
        self.assertEqual(problems(tree(job("${{ github.event_name == 'workflow_dispatch' && inputs.x }}"))), [])
        widened = "${{ github.event_name == 'workflow_dispatch' || github.event_name == 'pull_request' }}"
        self.assertEqual(len(problems(tree(job(widened)))), 1)

    def test_hosted_runners_and_push_only_workflows_are_out_of_scope(self):
        self.assertEqual(problems(tree(job(runs_on="ubuntu-latest"))), [])
        self.assertEqual(problems(tree(job(on="push"))), [])

    def test_pull_request_target_and_reusable_calls(self):
        self.assertEqual(len(problems(tree(job(f"${{{{ {GUARD} }}}}", on="pull_request_target")))), 1)
        call = "on: pull_request\njobs:\n  a:\n    uses: ./.github/workflows/other.yml\n"
        self.assertEqual(len(problems(tree(call))), 1)


if __name__ == "__main__":
    unittest.main()
