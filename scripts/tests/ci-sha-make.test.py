#!/usr/bin/env python3
"""`make ci-sha SHA=<sha>` runs on the host with its SHA, never in the test-isolation container.

ci-sha pushes a ci-verify branch and dispatches CI, so it needs the operator's git and gh. The isolated-goal
pattern `ci-%` once caught it and handed it to scripts/qa/test-isolation.py, which ran without SHA (or credentials).
Each test drops the isolation boundary from the environment so make takes the host path even inside CI's container.
"""

from __future__ import annotations

import os
import subprocess
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SHA = "0123456789abcdef0123456789abcdef01234567"


def make_dry_run(*args: str) -> subprocess.CompletedProcess[str]:
    env = {k: v for k, v in os.environ.items() if k not in {"LONGHOUSE_TEST_BOUNDARY", "LONGHOUSE_TEST_BOUNDARY_NONCE", "LONGHOUSE_TEST_ISOLATED"}}
    return subprocess.run(["make", "-n", "--no-print-directory", *args], cwd=ROOT, env=env, capture_output=True, text=True, check=False)


class CiShaMakeTests(unittest.TestCase):
    def test_ci_sha_passes_its_sha_to_the_script_on_the_host(self):
        result = make_dry_run("ci-sha", f"SHA={SHA}")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertIn(f"./scripts/ops/ci-for-sha.sh {SHA}", result.stdout)
        self.assertNotIn("test-isolation.py", result.stdout)

    def test_a_test_goal_still_goes_to_the_isolation_container(self):
        # The control: the host path above is ci-sha's own, not a dry run that never dispatches anything.
        result = make_dry_run("test")
        self.assertIn('test-isolation.py --target "test"', result.stdout)


if __name__ == "__main__":
    unittest.main()
