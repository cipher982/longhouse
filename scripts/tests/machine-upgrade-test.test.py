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


if __name__ == "__main__":
    unittest.main()
