#!/usr/bin/env python3
"""Candidate selection, the soak, the machine signal and the compatibility gate of Promote Machine Release, and the
engine-compat receipt for the candidate engine against an older server."""

from __future__ import annotations

import importlib.util
import json
import sys
import unittest
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))


def load(name: str, path: str):
    spec = importlib.util.spec_from_file_location(name, ROOT / path)
    assert spec and spec.loader
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


promote = load("promote_machine_release", "scripts/ops/promote_machine_release.py")
receipt_module = load("engine_compat_receipt", "scripts/qa/engine_compat_receipt.py")

NOW = datetime(2026, 12, 8, 12, 0, tzinfo=timezone.utc)
SHA = "a" * 40
OLD_SERVER = "b" * 40


def release(tag: str, *, pre: bool, draft: bool = False, built_hours_ago: float | None = 30) -> dict:
    assets = []
    if built_hours_ago is not None:
        assets = [{"name": promote.COMPLETE_MARKER, "createdAt": (NOW - timedelta(hours=built_hours_ago)).isoformat()}]
    return {"tagName": tag, "isPrerelease": pre, "isDraft": draft, "publishedAt": (NOW - timedelta(hours=40)).isoformat(), "assets": assets}


def machine(name: str, *, status="healthy", stale=False, age=60, update=None) -> dict:
    return {"machine": {"machine_name": name, "device_id": name},
            "sync": {"status": status, "status_reason": "ok", "stale": stale, "report_age_seconds": age, "update": update}}


DEV_UPDATE = {"policy": "apply", "installed_version": "0.1.94", "blocked_reason": "non_release_build"}


class PickCandidate(unittest.TestCase):
    def test_the_newest_prerelease_newer_than_stable(self):
        chosen, _ = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.96", pre=True), release("v0.1.97", pre=True)])
        self.assertEqual(chosen["tagName"], "v0.1.97")

    def test_a_prerelease_older_than_stable_was_superseded(self):
        chosen, why = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.94", pre=True)])
        self.assertIsNone(chosen)
        self.assertIn("no prerelease", why)

    def test_drafts_and_odd_tags_are_never_candidates(self):
        chosen, _ = promote.pick_candidate([release("v0.1.96", pre=True, draft=True), release("nightly", pre=True)])
        self.assertIsNone(chosen)

    def test_a_named_version_must_be_a_waiting_prerelease(self):
        chosen, why = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.96", pre=True)], "v0.1.95")
        self.assertIsNone(chosen)
        self.assertIn("not a prerelease", why)

    def test_versions_compare_numerically(self):
        chosen, _ = promote.pick_candidate([release("v0.1.9", pre=False), release("v0.1.10", pre=True)])
        self.assertEqual(chosen["tagName"], "v0.1.10")


class Soak(unittest.TestCase):
    def test_counts_from_when_the_release_became_installable(self):
        self.assertEqual(promote.soak_problems(release("v1.0.1", pre=True, built_hours_ago=30), NOW, 24), [])
        self.assertTrue(promote.soak_problems(release("v1.0.1", pre=True, built_hours_ago=3), NOW, 24))

    def test_a_release_still_being_built_has_not_started_soaking(self):
        (problem,) = promote.soak_problems(release("v1.0.1", pre=True, built_hours_ago=None), NOW, 24)
        self.assertIn("still being built", problem)


class MachineSignal(unittest.TestCase):
    def problems(self, machines, names=("cinder",), version="v0.1.96"):
        return promote.machine_signal_problems({"machines": machines}, version, set(names), NOW)

    def test_a_healthy_dev_build_machine_passes(self):
        self.assertEqual(self.problems([machine("cinder", update=DEV_UPDATE)]), [])

    def test_no_signal_source_fails_closed(self):
        self.assertTrue(promote.machine_signal_problems(None, "v0.1.96", {"cinder"}, NOW))

    def test_no_named_machines_fails_closed(self):
        self.assertTrue(promote.machine_signal_problems({"machines": []}, "v0.1.96", set(), NOW))

    def test_a_missing_machine_holds(self):
        self.assertIn("not in the machines list", self.problems([machine("other", update=DEV_UPDATE)])[0])

    def test_a_broken_machine_holds(self):
        self.assertTrue(any("broken" in p for p in self.problems([machine("cinder", status="broken", update=DEV_UPDATE)])))

    def test_a_stale_heartbeat_holds(self):
        self.assertTrue(self.problems([machine("cinder", stale=True, age=9999, update=DEV_UPDATE)]))

    def test_an_update_error_holds(self):
        self.assertTrue(any("update error" in p for p in self.problems([machine("cinder", update={**DEV_UPDATE, "last_error": "download failed"})])))

    def test_a_pin_below_the_candidate_is_a_rollback_and_holds(self):
        self.assertTrue(any("rollback" in p for p in self.problems([machine("cinder", update={**DEV_UPDATE, "pinned_version": "0.1.94"})])))

    def test_a_release_build_must_have_taken_the_candidate(self):
        held = {"policy": "apply", "installed_version": "0.1.95", "blocked_reason": None}
        took = {"policy": "apply", "installed_version": "0.1.96", "blocked_reason": None}
        self.assertTrue(any("has not taken" in p for p in self.problems([machine("cinder", update=held)])))
        self.assertEqual(self.problems([machine("cinder", update=took)]), [])

    def test_a_release_build_that_does_not_apply_has_not_run_it(self):
        notify = {"policy": "notify", "installed_version": "0.1.96", "blocked_reason": "policy_notify"}
        self.assertTrue(self.problems([machine("cinder", update=notify)]))

    def test_every_named_machine_counts(self):
        problems = self.problems([machine("cinder", update=DEV_UPDATE), machine("cube-ws", status="broken", update=DEV_UPDATE)], names=("cinder", "cube-ws"))
        self.assertTrue(all(p.startswith("cube-ws") for p in problems) and problems)


class Compat(unittest.TestCase):
    GOOD = {"result": "passed", "direction": "new-engine-old-server", "engine_release_tag": "v0.1.96", "source_sha": SHA, "server_sha": OLD_SERVER}

    def test_a_passed_receipt_for_this_release_and_server(self):
        self.assertEqual(promote.compat_problems(self.GOOD, "v0.1.96", SHA, OLD_SERVER), [])

    def test_no_receipt_blocks(self):
        self.assertTrue(promote.compat_problems(None, "v0.1.96", SHA, OLD_SERVER))

    def test_unknown_server_blocks(self):
        self.assertTrue(promote.compat_problems(self.GOOD, "v0.1.96", SHA, None))

    def test_skipped_and_failed_do_not_pass(self):
        for result in ("skipped", "failed"):
            self.assertTrue(promote.compat_problems({**self.GOOD, "result": result}, "v0.1.96", SHA, OLD_SERVER))

    def test_the_other_direction_does_not_count(self):
        self.assertTrue(promote.compat_problems({**self.GOOD, "direction": None}, "v0.1.96", SHA, OLD_SERVER))

    def test_a_receipt_against_a_newer_server_than_the_oldest_serving_now_does_not_count(self):
        self.assertTrue(promote.compat_problems({**self.GOOD, "server_sha": "c" * 40}, "v0.1.96", SHA, OLD_SERVER))

    def test_a_receipt_for_another_release_does_not_count(self):
        self.assertTrue(promote.compat_problems(self.GOOD, "v0.1.97", "d" * 40, OLD_SERVER))

    def test_a_failure_is_not_retried_every_hour(self):
        fresh = {**self.GOOD, "result": "failed", "recorded_at": (NOW - timedelta(hours=1)).isoformat()}
        stale = {**fresh, "recorded_at": (NOW - timedelta(hours=7)).isoformat()}
        self.assertTrue(promote.compat_is_current(fresh, SHA, OLD_SERVER, NOW))
        self.assertFalse(promote.compat_is_current(stale, SHA, OLD_SERVER, NOW))
        self.assertTrue(promote.compat_is_current(self.GOOD, SHA, OLD_SERVER, NOW))
        self.assertFalse(promote.compat_is_current(None, SHA, OLD_SERVER, NOW))


class OldestServer(unittest.TestCase):
    def test_the_ancestor_of_the_others(self):
        ancestors = {("a", "b"), ("a", "c"), ("b", "c")}
        is_ancestor = lambda x, y: (x, y) in ancestors  # noqa: E731
        self.assertEqual(promote.oldest_server(["c", "a", "b"], is_ancestor), "a")
        self.assertEqual(promote.oldest_server(["c", "c"], is_ancestor), "c")
        self.assertIsNone(promote.oldest_server([], is_ancestor))


class Gate(unittest.TestCase):
    def gate(self, **over):
        args = dict(sha=SHA, now=NOW, soak_hours=24, receipt=Compat.GOOD, server_sha=OLD_SERVER,
                    summary={"machines": [machine("cinder", update=DEV_UPDATE)]}, candidate_machines={"cinder"})
        args.update(over)
        return promote.gate(release("v0.1.96", pre=True), **args)

    def test_everything_holding_promotes(self):
        self.assertEqual(self.gate(), [])

    def test_each_gate_alone_blocks(self):
        self.assertTrue(self.gate(soak_hours=48))
        self.assertTrue(self.gate(receipt=None))
        self.assertTrue(self.gate(summary=None))

    def test_the_override_replaces_only_the_machine_signal(self):
        self.assertEqual(self.gate(summary=None, signal_override="laptop is off"), [])
        self.assertTrue(self.gate(summary=None, signal_override="x", receipt=None))
        self.assertTrue(self.gate(summary=None, signal_override="x", soak_hours=48))


class Workflows(unittest.TestCase):
    def test_cut_release_publishes_a_prerelease(self):
        source = (ROOT / "scripts/ops/cut_release.py").read_text()
        self.assertIn('"--verify-tag", "--prerelease"', source)

    def test_promotion_runs_the_compat_job_before_it_promotes(self):
        text = (ROOT / ".github/workflows/promote-machine-release.yml").read_text()
        self.assertIn("needs: [plan, compat]", text)
        self.assertIn("--engine-tag $TAG --server-sha $SERVER_SHA", text)
        self.assertIn("engine-compat-candidate", text)

    def test_the_installer_route_never_reads_the_release_list(self):
        for path in ("scripts/install.sh",):
            text = (ROOT / path).read_text()
            self.assertIn("releases/latest", text)
            self.assertNotIn("api.github.com/repos/cipher982/longhouse/releases?", text)


class CandidateReceipt(unittest.TestCase):
    META = {"previous_release_tag": "v0.1.96", "release_tag": "v0.1.96", "asset": "longhouse-engine-linux-arm64",
            "platform": "linux-arm64", "engine_sha256": "c" * 64}

    def build(self, metadata, **kw):
        return receipt_module.build_receipt(metadata=metadata, junit=kw.get("junit"), lifecycle_log=kw.get("log"),
                                            source_sha=SHA, now=NOW, environ={}, server_sha=OLD_SERVER)

    def test_a_skipped_run_records_direction_and_server(self):
        receipt = self.build({"skipped": "no asset"})
        self.assertEqual((receipt["result"], receipt["direction"], receipt["server_sha"]), ("skipped", "new-engine-old-server", OLD_SERVER))

    def test_a_run_without_reports_is_not_passed(self):
        with self.assertRaises(receipt_module.NotPassed):
            self.build(self.META)

    def test_passed_carries_the_engine_release_and_the_server(self):
        import tempfile
        cases = "".join(
            f'<testcase classname="test_shipper_e2e.{m}" name="t"/>' if "[" not in m else f'<testcase classname="test_shipper_e2e" name="{m}"/>'
            for m in receipt_module.SHIPPING_COVERAGE.values()
        )
        log = "\n".join(receipt_module.LIFECYCLE_SCENARIOS.values()) + "\n" + receipt_module.LIFECYCLE_DONE + ")\n"
        with tempfile.TemporaryDirectory() as tmp:
            junit, logfile = Path(tmp) / "j.xml", Path(tmp) / "l.log"
            junit.write_text(f'<testsuite tests="7" failures="0" errors="0" skipped="0">{cases}</testsuite>')
            logfile.write_text(log)
            receipt = self.build(self.META, junit=junit, log=logfile)
        self.assertEqual((receipt["result"], receipt["engine_release_tag"], receipt["server_sha"], receipt["source_sha"]),
                         ("passed", "v0.1.96", OLD_SERVER, SHA))
        json.dumps(receipt)


if __name__ == "__main__":
    unittest.main()
