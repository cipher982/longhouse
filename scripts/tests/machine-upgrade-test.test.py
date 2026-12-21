#!/usr/bin/env python3
"""Unit tests for scripts/ci/machine_upgrade_test.py fail-fast checks."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def _load_module():
    spec = importlib.util.spec_from_file_location("machine_upgrade_test", ROOT / "scripts/ci/machine_upgrade_test.py")
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules["machine_upgrade_test"] = module
    spec.loader.exec_module(module)
    return module


upgrade_test = _load_module()


class PrereleaseChannelSupportTests(unittest.TestCase):
    def test_fails_fast_when_baseline_predates_candidate_channel(self):
        with self.assertRaises(upgrade_test.Failed) as ctx:
            upgrade_test._check_prerelease_channel_support(
                follow_channel=True,
                to_is_prerelease=True,
                from_tag="v0.1.90",
                from_version="0.1.90",
                to_tag="v0.1.96",
                status={
                    "checked_at": "2026-12-07T00:00:00Z",
                    "update_channel": None,
                    "latest_version": "0.1.90",
                },
            )
        message = str(ctx.exception)
        self.assertIn("v0.1.90", message)
        self.assertIn('channel: "candidate"', message)

    def test_does_not_fail_when_preconditions_do_not_match(self):
        base_status = {
            "checked_at": "2026-12-07T00:00:00Z",
            "update_channel": None,
            "latest_version": "0.1.90",
        }
        # Not following channel
        upgrade_test._check_prerelease_channel_support(
            follow_channel=False,
            to_is_prerelease=True,
            from_tag="v0.1.90",
            from_version="0.1.90",
            to_tag="v0.1.96",
            status=base_status,
        )
        # Target is not a prerelease
        upgrade_test._check_prerelease_channel_support(
            follow_channel=True,
            to_is_prerelease=False,
            from_tag="v0.1.90",
            from_version="0.1.90",
            to_tag="v0.1.96",
            status=base_status,
        )
        # Has not checked yet
        upgrade_test._check_prerelease_channel_support(
            follow_channel=True,
            to_is_prerelease=True,
            from_tag="v0.1.90",
            from_version="0.1.90",
            to_tag="v0.1.96",
            status={"checked_at": None, "update_channel": None, "latest_version": "0.1.90"},
        )
        # Baseline supports update_channel
        upgrade_test._check_prerelease_channel_support(
            follow_channel=True,
            to_is_prerelease=True,
            from_tag="v0.1.95",
            from_version="0.1.95",
            to_tag="v0.1.96",
            status={"checked_at": "2026-12-07T00:00:00Z", "update_channel": "candidate", "latest_version": "0.1.95"},
        )
        # Latest version already moved past baseline
        upgrade_test._check_prerelease_channel_support(
            follow_channel=True,
            to_is_prerelease=True,
            from_tag="v0.1.90",
            from_version="0.1.90",
            to_tag="v0.1.96",
            status={"checked_at": "2026-12-07T00:00:00Z", "update_channel": None, "latest_version": "0.1.96"},
        )


class ApiAllowanceTests(unittest.TestCase):
    """The v0.1.99 macOS run: the runner's address had no unauthenticated API allowance left."""

    def run_wait(self, seen, *, now=1000.0, follow_channel=True):
        calls = {"allowance": 0, "slept": []}

        def allowance():
            calls["allowance"] += 1
            return seen.pop(0) if seen else None

        evidence: dict = {}
        upgrade_test.wait_for_api_allowance(
            follow_channel=follow_channel,
            evidence=evidence,
            allowance=allowance,
            sleep=calls["slept"].append,
            now=lambda: now,
        )
        return calls, evidence

    def test_waits_for_a_near_reset_before_starting_the_engine(self):
        calls, evidence = self.run_wait([(0, 1300.0), (60, 4600.0)])
        self.assertEqual(calls["slept"], [305.0])
        self.assertEqual(evidence["github_api_allowance_before"], {"remaining": 0, "reset": 1300.0})
        self.assertEqual(evidence["github_api_allowance_after_wait"]["remaining"], 60)

    def test_waits_out_a_whole_hour_but_not_a_reset_that_is_never_near(self):
        calls, _ = self.run_wait([(0, 1000.0 + 59 * 60), (60, 9000.0)])
        self.assertEqual(calls["slept"], [59 * 60 + 5.0])
        with self.assertRaises(upgrade_test.Failed) as ctx:
            self.run_wait([(0, 1000.0 + 90 * 60)])
        self.assertIn("this is the runner, not the release", str(ctx.exception))

    def test_enough_allowance_or_no_answer_starts_at_once(self):
        calls, _ = self.run_wait([(60, 4600.0)])
        self.assertEqual(calls["slept"], [])
        calls, evidence = self.run_wait([])
        self.assertEqual(calls["slept"], [])
        self.assertIsNone(evidence["github_api_allowance_before"])

    def test_a_pinned_target_makes_no_api_request_and_does_not_wait(self):
        calls, evidence = self.run_wait([(0, 1300.0)], follow_channel=False)
        self.assertEqual(calls["allowance"], 0)
        self.assertEqual(evidence, {})


if __name__ == "__main__":
    unittest.main()
