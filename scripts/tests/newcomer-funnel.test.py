#!/usr/bin/env python3
"""The newcomer funnel (scripts/ops/newcomer_funnel.py): stage times from stranger-run receipts, targets, drop-off."""

from __future__ import annotations

import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import newcomer_funnel as funnel  # noqa: E402

PATH = funnel.Path(
    gate="g",
    title="Test path",
    stages=(
        funnel.Stage("Sign up", "sign up", 60, ("signup", "email-verify")),
        funnel.Stage("Connect", "connect", 100, ("install", "approve")),
    ),
)


def receipt(steps: list[list], passed: bool = True, at: str = "2026-12-09T22:36:01Z") -> dict:
    return {"passed": passed, "recorded_at": at, "details": {"stages": steps}}


class StageTimes(unittest.TestCase):
    def test_a_stage_is_the_sum_of_its_steps_and_setup_steps_are_left_out(self):
        r = receipt(
            [
                ["preflight", 5, True],
                ["signup", 2, True],
                ["email-verify", 9, True],
                ["install", 15, True],
                ["approve", 80, True],
            ]
        )
        s = funnel.summarize(PATH, [r])
        self.assertEqual([st["newest_seconds"] for st in s["stages"]], [11, 95])
        self.assertEqual(s["median_total_seconds"], 106)
        self.assertEqual(s["stages"][1]["slowest_step"], {"step": "approve", "seconds": 80})

    def test_median_and_slowest_come_from_passing_runs_only(self):
        runs = [
            receipt(
                [
                    ["signup", 1, True],
                    ["email-verify", 9, True],
                    ["install", 10, True],
                    ["approve", 100, True],
                ]
            ),
            receipt(
                [
                    ["signup", 1, True],
                    ["email-verify", 9, True],
                    ["install", 300, False],
                ],
                passed=False,
            ),
            receipt(
                [
                    ["signup", 1, True],
                    ["email-verify", 19, True],
                    ["install", 10, True],
                    ["approve", 120, True],
                ]
            ),
            receipt(
                [
                    ["signup", 1, True],
                    ["email-verify", 29, True],
                    ["install", 10, True],
                    ["approve", 140, True],
                ]
            ),
        ]
        connect = funnel.summarize(PATH, runs)["stages"][1]
        self.assertEqual(
            (
                connect["newest_seconds"],
                connect["median_seconds"],
                connect["slowest_seconds"],
            ),
            (110, 130, 150),
        )
        self.assertTrue(connect["over_target"])

    def test_a_stage_the_run_never_had_is_unknown_not_zero(self):
        s = funnel.summarize(PATH, [receipt([["signup", 2, True], ["email-verify", 9, True]])])
        self.assertIsNone(s["stages"][1]["newest_seconds"])
        self.assertIsNone(s["median_total_seconds"])

    def test_only_the_newest_runs_count(self):
        old = receipt([["signup", 50, True], ["email-verify", 50, True]])
        new = receipt([["signup", 1, True], ["email-verify", 1, True]])
        self.assertEqual(funnel.summarize(PATH, [new, old], runs=1)["stages"][0]["median_seconds"], 2)


class DropOff(unittest.TestCase):
    def test_a_failed_run_counts_at_the_stage_of_its_first_failed_step(self):
        runs = [
            receipt(
                [
                    ["signup", 1, True],
                    ["email-verify", 9, True],
                    ["install", 300, False],
                ],
                passed=False,
            ),
            receipt([["signup", 1, True], ["email-verify", 90, False]], passed=False),
            receipt([["preflight", 1, False]], passed=False),
        ]
        self.assertEqual(
            funnel.summarize(PATH, runs)["failed_runs_stopped_at"],
            {"Connect": 1, "Sign up": 1, "setup (preflight)": 1},
        )

    def test_a_failed_run_with_no_failed_step_counts_where_it_ended(self):
        r = receipt(
            [["signup", 1, True], ["email-verify", 9, True], ["install", 10, True]],
            passed=False,
        )
        self.assertEqual(funnel.summarize(PATH, [r])["failed_runs_stopped_at"], {"Connect": 1})


class Report(unittest.TestCase):
    def test_the_report_flags_a_stage_over_its_target_and_names_what_no_robot_measures(
        self,
    ):
        r = receipt(
            [
                ["signup", 1, True],
                ["email-verify", 9, True],
                ["install", 10, True],
                ["approve", 200, True],
            ]
        )
        text = funnel.render([funnel.summarize(PATH, [r])])
        connect = next(line for line in text.splitlines() if line.strip().startswith("Connect "))
        self.assertIn("OVER", connect)
        self.assertIn("approve", connect)
        self.assertIn("Get the iPhone app", text)

    def test_every_real_path_has_targets_and_distinct_steps(self):
        for path in funnel.PATHS:
            steps = [step for stage in path.stages for step in stage.steps]
            self.assertEqual(len(steps), len(set(steps)), path.title)
            self.assertTrue(all(stage.target_seconds > 0 for stage in path.stages))


if __name__ == "__main__":
    unittest.main()
