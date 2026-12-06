#!/usr/bin/env python3
"""The engine-compat receipt says passed only for a smoke that actually ran."""

from __future__ import annotations

import importlib.util
import json
import re
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("engine_compat_receipt", ROOT / "scripts" / "qa" / "engine_compat_receipt.py")
assert SPEC and SPEC.loader
receipt_module = importlib.util.module_from_spec(SPEC)
sys.modules["engine_compat_receipt"] = receipt_module
SPEC.loader.exec_module(receipt_module)

SHA = "a" * 40
PREVIOUS = {
    "previous_release_tag": "v0.1.59",
    "asset": "longhouse-engine-linux-arm64",
    "platform": "linux-arm64",
    "engine_sha256": "c" * 64,
}


COVERAGE = receipt_module.SHIPPING_COVERAGE
FULL_LOG = "\n".join(receipt_module.LIFECYCLE_SCENARIOS.values()) + "\n" + receipt_module.LIFECYCLE_DONE + ", fault matrix skipped)\n"


def case_name(marker: str) -> tuple[str, str]:
    return ("test_shipper_e2e", marker) if "[" in marker else (f"test_shipper_e2e.{marker}", "test_session_appears_in_db")


def junit(*, drop: str | None = None, failures: int = 0, errors: int = 0, skipped: int = 0) -> str:
    """One passing testcase per launch-tier provider, the first `failures`/`errors`/`skipped` of them marked."""
    cases = []
    for index, (provider, marker) in enumerate(COVERAGE.items()):
        if provider == drop:
            continue
        classname, name = case_name(marker)
        inner = "<failure/>" if index < failures else "<error/>" if index < failures + errors else "<skipped/>" if index < failures + errors + skipped else ""
        cases.append(f'<testcase classname="{classname}" name="{name}">{inner}</testcase>')
    total = len(cases)
    return (
        f'<?xml version="1.0"?><testsuites><testsuite name="pytest" tests="{total}" failures="{failures}" '
        f'errors="{errors}" skipped="{skipped}">{"".join(cases)}</testsuite></testsuites>'
    )


class EngineCompatReceiptTests(unittest.TestCase):
    def write(self, *, metadata: dict, report: str | None, log: str | None = FULL_LOG) -> tuple[int, dict | None]:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "previous.json").write_text(json.dumps(metadata))
            argv = ["--metadata", str(root / "previous.json"), "--output", str(root / "receipt.json"), "--source-sha", SHA]
            if report is not None:
                (root / "junit.xml").write_text(report)
                argv += ["--junit", str(root / "junit.xml")]
            if log is not None:
                (root / "lifecycle.log").write_text(log)
                argv += ["--lifecycle-log", str(root / "lifecycle.log")]
            code = receipt_module.main(argv)
            out = root / "receipt.json"
            return code, json.loads(out.read_text()) if out.exists() else None

    def test_a_clean_run_passes_and_names_the_engine_it_used(self) -> None:
        code, receipt = self.write(metadata=PREVIOUS, report=junit())
        self.assertEqual(code, 0)
        self.assertEqual(receipt["schema"], "longhouse.engine-compat.v2")
        self.assertEqual(receipt["result"], "passed")
        self.assertEqual(receipt["source_sha"], SHA)
        self.assertEqual(receipt["previous_release_tag"], "v0.1.59")
        self.assertEqual(receipt["previous_engine"]["engine_sha256"], "c" * 64)
        self.assertEqual(receipt["counts"]["tests"], len(COVERAGE))
        self.assertEqual(receipt["shipping_providers"], sorted(COVERAGE))

    def test_every_launch_tier_provider_in_the_contract_is_covered(self) -> None:
        contract = (ROOT / "schemas" / "managed_providers.yml").read_text(encoding="utf-8")
        launch = re.findall(r"^- provider: (\w+)\n(?:(?!^- provider:).*\n)*?  support_tier: launch", contract, re.M)
        self.assertEqual(sorted(launch), sorted(COVERAGE))

    def test_all_tests_skipped_is_not_a_pass(self) -> None:
        # pytest exits 0 when the fixture skips (for example the engine binary was not found).
        code, receipt = self.write(metadata=PREVIOUS, report=junit(skipped=len(COVERAGE)))
        self.assertEqual(code, 1)
        self.assertIsNone(receipt)

    def test_any_skip_failure_or_error_is_not_a_pass(self) -> None:
        for report in (junit(skipped=1), junit(failures=1), junit(errors=1), junit(drop="claude").replace("tests=\"6\"", "tests=\"0\"")):
            code, receipt = self.write(metadata=PREVIOUS, report=report)
            self.assertEqual(code, 1, report)
            self.assertIsNone(receipt)

    def test_a_launch_provider_without_a_passing_shipping_test_is_not_a_pass(self) -> None:
        for provider in COVERAGE:
            code, receipt = self.write(metadata=PREVIOUS, report=junit(drop=provider))
            self.assertEqual(code, 1, provider)
            self.assertIsNone(receipt)

    def test_a_lifecycle_scenario_that_did_not_print_its_line_is_not_a_pass(self) -> None:
        for name, line in receipt_module.LIFECYCLE_SCENARIOS.items():
            code, receipt = self.write(metadata=PREVIOUS, report=junit(), log=FULL_LOG.replace(line, ""))
            self.assertEqual(code, 1, name)
            self.assertIsNone(receipt)
        code, receipt = self.write(metadata=PREVIOUS, report=junit(), log=FULL_LOG.replace(receipt_module.LIFECYCLE_DONE, ""))
        self.assertEqual(code, 1)

    def test_no_lifecycle_log_means_the_control_smoke_did_not_run(self) -> None:
        code, receipt = self.write(metadata=PREVIOUS, report=junit(), log=None)
        self.assertEqual(code, 1)
        self.assertIsNone(receipt)

    def test_no_report_means_the_smoke_did_not_run(self) -> None:
        code, receipt = self.write(metadata=PREVIOUS, report=None)
        self.assertEqual(code, 1)
        self.assertIsNone(receipt)

    def test_no_previous_release_is_recorded_as_skipped_never_passed(self) -> None:
        code, receipt = self.write(metadata={"skipped": "no published release precedes the candidate"}, report=None)
        self.assertEqual(code, 0)
        self.assertEqual(receipt["result"], "skipped")
        self.assertIn("no published release", receipt["reason"])
        self.assertNotIn("previous_release_tag", receipt)

    def test_metadata_without_the_engine_identity_is_refused(self) -> None:
        code, receipt = self.write(metadata={"previous_release_tag": "v0.1.59"}, report=junit())
        self.assertEqual(code, 1)
        self.assertIsNone(receipt)


if __name__ == "__main__":
    unittest.main(verbosity=1)
