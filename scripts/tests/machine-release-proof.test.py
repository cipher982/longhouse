#!/usr/bin/env python3
"""The proof of a published machine release: its upgrade receipts, the oldest serving server, and the engine-compat
receipt for its engine against that server."""

from __future__ import annotations

import importlib.util
import json
import sys
import unittest
from datetime import datetime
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


proof = load("machine_release_proof", "scripts/ops/machine_release_proof.py")
receipt_module = load("engine_compat_receipt", "scripts/qa/engine_compat_receipt.py")

NOW = datetime(2026, 12, 8, 12, 0, tzinfo=timezone.utc)
SHA = "a" * 40
OLD_SERVER = "b" * 40


class OldestServer(unittest.TestCase):
    def test_the_ancestor_of_the_others(self):
        ancestors = {("a", "b"), ("a", "c"), ("b", "c")}
        is_ancestor = lambda x, y: (x, y) in ancestors  # noqa: E731
        self.assertEqual(proof.oldest_server(["c", "a", "b"], is_ancestor), "a")
        self.assertEqual(proof.oldest_server(["c", "c"], is_ancestor), "c")
        self.assertIsNone(proof.oldest_server([], is_ancestor))

    def test_divergent_lines_never_fall_back_to_the_newest_server(self):
        self.assertIsNone(proof.oldest_server(["a", "b"], lambda x, y: False))

    def test_a_server_that_cannot_be_read_refuses_instead_of_dropping_out(self):
        tenants = {"instances": [{"status": "active", "subdomain": "alice", "server": "customers", "url": "https://alice.longhouse.ai"},
                                 {"status": "deprovisioned", "subdomain": "bob", "server": "old", "url": "https://bob.longhouse.ai"}]}
        reads = {proof.plan.HEALTH_URL: "a" * 40}
        env = {"PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN": "x"}
        with self.assertRaises(proof.Refused) as raised:
            proof.serving_shas(env, reads.get, lambda path: tenants)
        self.assertIn("customers", str(raised.exception))
        reads["https://alice.longhouse.ai/api/health"] = "b" * 40
        self.assertEqual(proof.serving_shas(env, reads.get, lambda path: tenants), ["a" * 40, "b" * 40])
        self.assertEqual(proof.serving_shas({}, reads.get, lambda path: tenants), ["a" * 40])
        with self.assertRaises(proof.Refused):
            proof.serving_shas({}, lambda url: None, lambda path: tenants)


class Bytes(unittest.TestCase):
    RECEIPT = {"engine": {"asset": "longhouse-engine-linux-x64", "engine_sha256": "e" * 64}, "facade_sha256": "f" * 64}
    MANIFEST = f"{'e' * 64}  longhouse-engine-linux-x64\n{'f' * 64}  longhouse-linux-x64\n{'0' * 64}  other\n"

    def test_the_release_still_holds_the_tested_bytes(self):
        self.assertEqual(proof.bytes_problems(self.RECEIPT, self.MANIFEST), [])

    def test_a_replaced_asset_blocks(self):
        swapped = self.MANIFEST.replace("e" * 64, "9" * 64)
        self.assertTrue(any("longhouse-engine-linux-x64" in p for p in proof.bytes_problems(self.RECEIPT, swapped)))

    def test_an_unreadable_manifest_blocks(self):
        self.assertTrue(proof.bytes_problems(self.RECEIPT, None))


class Upgrade(unittest.TestCase):
    GOOD = {"result": "passed", "kind": "machine-upgrade", "to_tag": "v0.1.96", "from_tag": "v0.1.95", "source_sha": SHA, "restart_mode": "automatic"}
    BYTES = {
        "linux": {"onboarding": "success", "engine": {"asset": "longhouse-engine-linux-x64", "engine_sha256": "e" * 64}, "facade_sha256": "f" * 64},
        "macos": {"engine": {"asset": "longhouse-engine-darwin-arm64", "engine_sha256": "d" * 64}, "facade_sha256": "c" * 64},
    }
    MAC_MANIFEST = f"{'d' * 64}  longhouse-engine-darwin-arm64\n{'c' * 64}  longhouse-darwin-arm64\n"
    MANIFEST = Bytes.MANIFEST + MAC_MANIFEST

    def receipts(self, **over):
        return {p: {**self.GOOD, "platform": p, **self.BYTES[p], **over} for p in ("linux", "macos")}

    def problems(self, receipts, checksums=None):
        return proof.upgrade_problems(receipts, "v0.1.96", SHA, self.MANIFEST if checksums is None else checksums)

    def test_a_passed_receipt_per_platform_holds(self):
        self.assertEqual(self.problems(self.receipts()), [])

    def test_no_receipts_block_and_say_how_to_record_them(self):
        problems = self.problems(None)
        self.assertEqual(len(problems), 2)
        self.assertIn("verify-machine-upgrade.yml -f to_tag=v0.1.96", problems[0])

    def test_each_platform_is_required(self):
        for missing in ("linux", "macos"):
            receipts = self.receipts()
            receipts[missing] = None
            self.assertTrue(any(missing in p for p in self.problems(receipts)))

    def test_failed_and_skipped_do_not_pass(self):
        for result in ("failed", "skipped"):
            self.assertEqual(len(self.problems(self.receipts(result=result))), 2)

    def test_a_receipt_for_another_release_or_commit_does_not_count(self):
        self.assertTrue(self.problems(self.receipts(to_tag="v0.1.95")))
        self.assertTrue(self.problems(self.receipts(source_sha="9" * 40)))

    def test_a_receipt_stored_under_the_wrong_platform_does_not_count(self):
        receipts = self.receipts()
        receipts["macos"] = {**receipts["linux"]}
        self.assertTrue(self.problems(receipts))

    def test_the_upgrade_must_start_from_an_older_release(self):
        self.assertTrue(self.problems(self.receipts(from_tag="v0.1.96")))
        self.assertTrue(self.problems(self.receipts(from_tag="v0.1.97")))
        self.assertTrue(self.problems(self.receipts(from_tag="")))

    def test_an_upgrade_that_needed_a_hand_restart_does_not_count(self):
        for mode in ("kickstart_fallback", None):
            problems = self.problems(self.receipts(restart_mode=mode))
            self.assertEqual(len(problems), 2)
            self.assertIn("hand restart", problems[0])

    def test_linux_needs_the_onboarding_step_even_when_upgrade_passed(self):
        for outcome in (None, "failure", "skipped", "cancelled"):
            self.assertIn("Linux onboarding", self.problems(self.receipts(onboarding=outcome))[0])

    def test_the_release_must_still_hold_the_upgraded_bytes(self):
        self.assertTrue(self.problems(self.receipts(), self.MANIFEST.replace("d" * 64, "9" * 64)))
        self.assertTrue(self.problems(self.receipts(), "0" * 64 + "  other\n"))


class UpgradeReceiptAuthenticity(unittest.TestCase):
    class Stored:
        def __init__(self, run_id, body):
            self.run_id, self.body = run_id, body

        def json(self, name):
            return self.body

    class Store:
        def __init__(self, by_kind):
            self.by_kind = by_kind

        def instances(self, kind, subject):
            return self.by_kind.get(kind, [])

    def lookup(self, runs, kinds=("machine-upgrade-linux", "machine-upgrade-macos")):
        store = self.Store({k: [self.Stored(i, {"result": "passed", "kind": k}) for i in (1,)] for k in kinds})
        github = lambda *args: runs.get(args[1].rsplit("/", 1)[1])  # noqa: E731
        return proof.upgrade_receipts("v0.1.96", SHA, store=store, github=github)

    RUN = {"path": proof.UPGRADE_WORKFLOW_PATH, "head_branch": "v0.1.96", "repository": {"full_name": proof.REPO}}

    def test_a_run_of_the_upgrade_workflow_on_the_release_tag_or_main_counts(self):
        for branch in ("v0.1.96", "main"):
            found = self.lookup({"1": {**self.RUN, "head_branch": branch}})
            self.assertTrue(all(found.values()))

    def test_another_workflow_branch_or_repository_does_not_count(self):
        for bad in ({"path": ".github/workflows/verify-engine-compat.yml"}, {"head_branch": "some-branch"}, {"head_branch": "v0.1.95"},
                    {"repository": {"full_name": "someone/fork"}}):
            found = self.lookup({"1": {**self.RUN, **bad}})
            self.assertEqual(found, {"linux": None, "macos": None})

    def test_a_later_failed_run_does_not_hide_an_earlier_pass(self):
        kind = "machine-upgrade-linux"
        store = self.Store({kind: [self.Stored(2, {"result": "failed"}), self.Stored(1, {"result": "passed", "onboarding": "success"})]})
        found = proof.upgrade_receipts("v0.1.96", SHA, store=store, github=lambda *a: self.RUN)
        self.assertEqual(found["linux"]["result"], "passed")
        only_failed = self.Store({kind: [self.Stored(2, {"result": "failed", "reason": "x"})]})
        found = proof.upgrade_receipts("v0.1.96", SHA, store=only_failed, github=lambda *a: self.RUN)
        self.assertEqual(found["linux"]["reason"], "x")

    def test_a_platform_without_a_receipt_is_none(self):
        found = self.lookup({"1": self.RUN}, kinds=("machine-upgrade-linux",))
        self.assertIsNone(found["macos"])
        self.assertIsNotNone(found["linux"])


class Workflows(unittest.TestCase):
    def test_the_upgrade_check_runs_on_both_platforms_and_writes_the_receipts_read_here(self):
        text = (ROOT / proof.UPGRADE_WORKFLOW_PATH).read_text()
        self.assertIn("os: ubuntu-24.04", text)
        self.assertIn("macos-latest", text)
        self.assertIn('ci_receipts.py put "machine-upgrade-$platform"', text)
        self.assertIn("runs-on: ci-gate", text.split("\n  record:\n", 1)[1])  # the store is unreachable from hosted runners
        self.assertEqual(proof.UPGRADE_PLATFORMS, ("linux", "macos"))

    def test_the_compat_check_needs_a_pass_and_runs_the_release_without_the_production_token(self):
        text = (ROOT / ".github/workflows/verify-engine-compat.yml").read_text()
        server, compat = text.split("\n  compat:\n", 1)
        self.assertIn("machine_release_proof.py oldest-server", server)
        self.assertIn("--engine-tag $TAG --server-sha $SERVER_SHA", compat)
        self.assertIn(""".result == "passed\"""", compat)
        self.assertNotIn("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN", compat)

    def test_the_installer_never_reads_the_release_list(self):
        text = (ROOT / "scripts/install.sh").read_text()
        self.assertIn("releases/latest", text)
        self.assertNotIn("api.github.com/repos/cipher982/longhouse/releases?", text)


class ReverseReceipt(unittest.TestCase):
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
