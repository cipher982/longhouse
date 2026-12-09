#!/usr/bin/env python3
"""The launch gate table (scripts/ops/launch_gates.py): receipts, freshness, the two-release stranger rule, parity."""

from __future__ import annotations

import datetime as dt
import importlib.util
import json
import sys
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
spec = importlib.util.spec_from_file_location("launch_gates", ROOT / "scripts/ops/launch_gates.py")
assert spec and spec.loader
gates = importlib.util.module_from_spec(spec)
sys.modules["launch_gates"] = gates
spec.loader.exec_module(gates)

NOW = dt.datetime(2026, 12, 8, 12, 0, tzinfo=dt.UTC)
TAGS = ["v0.1.95", "v0.1.94", "v0.1.93"]
SHAS = {"v0.1.95": "c95", "v0.1.94": "c94", "v0.1.93": "c93"}
# A linear history: c93 < m1 < c94 < m2 < c95 < m3
ORDER = ["c93", "m1", "c94", "m2", "c95", "m3"]


def is_in(ancestor: str, commit: str) -> bool:
    return ancestor in ORDER and commit in ORDER and ORDER.index(ancestor) <= ORDER.index(commit)


class FakeS3:
    def __init__(self) -> None:
        self.objects: dict[str, bytes] = {}
        self.bucket = "b"

    def put(self, key: str, data: bytes) -> None:
        self.objects[key] = data

    def get(self, key: str) -> bytes | None:
        return self.objects.get(key)

    def list(self, prefix: str, delimiter: str = "") -> tuple[list[str], list[str]]:
        prefixes = sorted({prefix + k[len(prefix) :].split("/")[0] + "/" for k in self.objects if k.startswith(prefix)})
        return [], prefixes


class FakeStore:
    def __init__(self) -> None:
        self.s3 = FakeS3()
        self.prefix = "receipts"


def drill(finished: dt.datetime, result: str = "success") -> str:
    return json.dumps(
        {
            "result": result,
            "integrity_check": "ok",
            "tenant": "t",
            "expected_marker": "m",
            "actual_marker": "m",
            "finished_at": finished.strftime("%Y-%m-%dT%H:%M:%SZ"),
        }
    )


HOST_FILES = {"cube": drill(NOW - dt.timedelta(days=3)), "clifford": drill(NOW - dt.timedelta(days=2))}


def context(receipts: gates.LaunchReceipts | None, host_files: dict[str, str] | None = None) -> gates.Context:
    files = HOST_FILES if host_files is None else host_files
    return gates.Context(tags=TAGS, receipts=receipts, now=NOW, sha_of=SHAS.__getitem__, is_in=is_in, host_file=lambda host, _: files[host])


def record(store: gates.LaunchReceipts, gate: str, *, passed: bool, at: dt.datetime, **kw) -> None:
    store.put(gate, gates.make_receipt(gate, passed=passed, summary=kw.pop("summary", "s"), now=at, **kw), now=at)


class LaunchGatesTest(unittest.TestCase):
    def setUp(self) -> None:
        self.store = gates.LaunchReceipts(FakeStore())  # type: ignore[arg-type]

    def test_no_receipt_is_never_run(self) -> None:
        ctx = context(self.store)
        self.assertEqual(gates.gate_paging(ctx).status, gates.NEVER)
        self.assertEqual(gates.gate_billing(ctx).status, gates.NEVER)

    def test_backups_read_the_drills_own_receipts(self) -> None:
        record(self.store, "host-loss-drill", passed=True, at=NOW - dt.timedelta(days=40))
        self.assertEqual(gates.gate_backups(context(self.store)).status, gates.PASS)
        old_tenant_drill = {**HOST_FILES, "cube": drill(NOW - dt.timedelta(days=33))}
        result = gates.gate_backups(context(self.store, old_tenant_drill))
        self.assertEqual(result.status, gates.FAIL)
        self.assertTrue(any("older than 32 days" in line for line in result.why), result.why)
        failed_cp_drill = {**HOST_FILES, "clifford": drill(NOW, result="failure")}
        self.assertEqual(gates.gate_backups(context(self.store, failed_cp_drill)).status, gates.FAIL)

    def test_billing_counts_only_a_live_mode_stripe_check(self) -> None:
        record(self.store, "billing-rehearsal", passed=True, at=NOW - dt.timedelta(days=1))
        record(self.store, "stripe-live-config", passed=True, at=NOW, details={"mode": "test"})
        self.assertEqual(gates.gate_billing(context(self.store)).status, gates.FAIL)
        record(self.store, "stripe-live-config", passed=True, at=NOW - dt.timedelta(hours=1), details={"mode": "live"})
        self.assertEqual(gates.gate_billing(context(self.store)).status, gates.PASS)

    def test_billing_rehearsal_proves_export_and_account_deletion(self) -> None:
        stages = [["signup", 1, True], ["export", 2, True], ["close-account", 3, True]]
        record(self.store, "billing-rehearsal", passed=True, at=NOW, details={"stages": stages})
        record(self.store, "selfhost-stranger-run", passed=True, at=NOW, release="v0.1.95", details={"uninstall_clean": True})
        self.assertEqual(gates.gate_leaving(context(self.store)).status, gates.PASS)
        stages[2][2] = False
        record(self.store, "billing-rehearsal", passed=False, at=NOW + dt.timedelta(seconds=1), details={"stages": stages})
        self.assertEqual(gates.gate_leaving(context(self.store)).status, gates.FAIL)

    def test_newest_receipt_decides_and_must_be_fresh(self) -> None:
        record(self.store, "synthetic-page", passed=True, at=NOW - dt.timedelta(days=20))
        ctx = context(self.store)
        result = gates.gate_paging(ctx)
        self.assertEqual(result.status, gates.FAIL)
        self.assertTrue(any("older than 14 days" in line for line in result.why))
        record(self.store, "synthetic-page", passed=True, at=NOW - dt.timedelta(days=1))
        self.assertEqual(gates.gate_paging(ctx).status, gates.PASS)
        record(self.store, "synthetic-page", passed=False, at=NOW - dt.timedelta(hours=1))
        self.assertEqual(gates.gate_paging(ctx).status, gates.FAIL)

    def test_recall_gate_holds_its_own_launch_thresholds(self) -> None:
        good = {"errors": 0, "cold": {"errors": 0}, "recall_at_5": 0.368, "false_negative_rate": 0.618, "p95_s": 1.34}
        record(self.store, "cold-open", passed=True, at=NOW - dt.timedelta(hours=2))
        at = NOW - dt.timedelta(hours=1)
        record(self.store, "recall-eval", passed=True, at=at, details=good)
        self.assertEqual(gates.gate_recall(context(self.store)).status, gates.PASS)
        for change in ({"recall_at_5": 0.25}, {"p95_s": 3.1}, {"cold": {"errors": 2}}, {"errors": 1}, {"false_negative_rate": None}):
            at += dt.timedelta(minutes=1)
            record(self.store, "recall-eval", passed=True, at=at, details={**good, **change})
            self.assertEqual(gates.gate_recall(context(self.store)).status, gates.FAIL, change)

    def test_release_bound_gate_needs_the_current_release(self) -> None:
        record(self.store, "selfhost-stranger-run", passed=True, at=NOW, release="v0.1.94")
        ctx = context(self.store)
        self.assertEqual(gates.gate_selfhost_stranger(ctx).status, gates.FAIL)
        record(self.store, "selfhost-stranger-run", passed=True, at=NOW + dt.timedelta(seconds=1), release="v0.1.95")
        self.assertEqual(gates.gate_selfhost_stranger(ctx).status, gates.PASS)

    def test_hosted_stranger_run_needs_two_consecutive_releases(self) -> None:
        ctx = context(self.store)
        record(self.store, "hosted-stranger-run", passed=True, at=NOW - dt.timedelta(days=3), subject="m2")
        self.assertEqual(gates.gate_hosted_stranger(ctx).status, gates.FAIL)  # only v0.1.94 covered
        record(self.store, "hosted-stranger-run", passed=False, at=NOW - dt.timedelta(days=1), subject="m3")
        self.assertEqual(gates.gate_hosted_stranger(ctx).status, gates.FAIL)  # the v0.1.95 run failed
        record(self.store, "hosted-stranger-run", passed=True, at=NOW, subject="m3")
        result = gates.gate_hosted_stranger(ctx)
        self.assertEqual(result.status, gates.PASS, result.why)

    def test_release_of_picks_the_newest_contained_tag(self) -> None:
        self.assertEqual(gates.release_of("m2", TAGS, SHAS.__getitem__, is_in), "v0.1.94")
        self.assertEqual(gates.release_of("c95", TAGS, SHAS.__getitem__, is_in), "v0.1.95")
        self.assertIsNone(gates.release_of("unknown", TAGS, SHAS.__getitem__, is_in))

    def test_parity_fails_on_any_unbuilt_claim(self) -> None:
        report = {
            "providers": ["codex", "antigravity"],
            "control": {
                "codex": {f: {"disposition": "implemented"} for f in gates.CLAIMED_CONTROLS},
                "antigravity": {
                    **{f: {"disposition": "implemented"} for f in gates.CLAIMED_CONTROLS},
                    "reattach": {"disposition": "not_implemented"},
                },
            },
            "signals": {
                s: {"providers": {"codex": {"disposition": "implemented"}, "antigravity": {"disposition": "implemented"}}}
                for s in gates.CLAIMED_SIGNALS
            },
        }
        self.assertEqual(gates.parity_gaps(report), ["antigravity reattach: not_implemented"])

    def test_receipts_are_write_once_and_listed_newest_first(self) -> None:
        record(self.store, "restore-drill", passed=True, at=NOW - dt.timedelta(days=2), summary="older")
        record(self.store, "restore-drill", passed=False, at=NOW, summary="newer")
        listed = self.store.list("restore-drill")
        self.assertEqual([r["summary"] for r in listed], ["newer", "older"])
        with self.assertRaises(ValueError):
            self.store.list("../escape")

    def test_prove_output_parses_pass_and_refusal(self) -> None:
        cells = gates.parse_prove("PASS claude/helm:steer 41.2 /tmp/x\nFAIL cursor/console  unusable: no model\n")
        self.assertEqual(cells, {"claude/helm:steer": "ok", "cursor/console": "unusable: no model"})

    def test_missing_inputs_come_from_infisical_and_unreadable_ones_are_named(self) -> None:
        env = {"CI_RECEIPTS_S3_BUCKET": "from-env"}
        asked: list[str] = []

        def reader(name: str) -> str:
            asked.append(name)
            if name == "CONTROL_PLANE_ADMIN_TOKEN":
                raise RuntimeError("403 forbidden")
            return f"value-of-{name}"

        unread = gates.load_secrets(env, reader)
        self.assertNotIn("LONGHOUSE_CI_RECEIPTS_S3_BUCKET", asked)  # the CI name already satisfies it
        self.assertEqual(env["LONGHOUSE_CANARY_CONTROL_PLANE_ADMIN_TOKEN"], "value-of-LONGHOUSE_CANARY_CONTROL_PLANE_ADMIN_TOKEN")
        self.assertEqual(list(unread), ["CONTROL_PLANE_ADMIN_TOKEN"])
        self.assertIn("403 forbidden", unread["CONTROL_PLANE_ADMIN_TOKEN"])

    def test_unreadable_receipts_are_could_not_read_never_a_failure(self) -> None:
        ctx = gates.Context(tags=TAGS, receipts=None, receipts_error="no credentials", now=NOW, sha_of=SHAS.__getitem__, is_in=is_in)
        results = gates.evaluate(ctx, ["paging", "billing", "hosted-stranger-run"])
        self.assertEqual({r.status for r in results}, {gates.UNREADABLE})
        unreadable_drill = {**HOST_FILES}
        record(self.store, "host-loss-drill", passed=True, at=NOW)

        def host_file(host: str, _path: str) -> str:
            if host == "clifford":
                raise RuntimeError("ssh: connect timed out")
            return unreadable_drill[host]

        ctx = gates.Context(tags=TAGS, receipts=self.store, now=NOW, sha_of=SHAS.__getitem__, is_in=is_in, host_file=host_file)
        self.assertEqual(gates.gate_backups(ctx).status, gates.UNREADABLE)

    def test_deploy_calm_needs_the_last_three_complete_days_under_budget(self) -> None:
        self.assertEqual(gates.gate_deploy_calm(context(self.store)).status, gates.NEVER)
        for back, passed in ((1, True), (2, True), (3, False)):
            day = (NOW - dt.timedelta(days=back)).date().isoformat()
            record(self.store, "deploy-calm", passed=passed, at=NOW - dt.timedelta(days=back - 1, hours=11), subject=day)
        result = gates.gate_deploy_calm(context(self.store))
        self.assertEqual(result.status, gates.FAIL)
        self.assertTrue(any("2026-12-05: OVER BUDGET" in line for line in result.why), result.why)
        # The day re-measured: its newest receipt decides.
        record(self.store, "deploy-calm", passed=True, at=NOW - dt.timedelta(hours=1), subject="2026-12-05")
        self.assertEqual(gates.gate_deploy_calm(context(self.store)).status, gates.PASS)

    def test_deploy_calm_missing_yesterday_fails_after_the_grace_hour(self) -> None:
        for back in (2, 3, 4):
            day = (NOW - dt.timedelta(days=back)).date().isoformat()
            record(self.store, "deploy-calm", passed=True, at=NOW - dt.timedelta(days=back - 1, hours=11), subject=day)
        result = gates.gate_deploy_calm(context(self.store))
        self.assertEqual(result.status, gates.FAIL)
        self.assertIn("2026-12-07: no receipt", result.why)
        early = gates.Context(tags=TAGS, receipts=self.store, now=NOW.replace(hour=1), sha_of=SHAS.__getitem__, is_in=is_in)
        self.assertEqual(gates.gate_deploy_calm(early).status, gates.PASS)

    def test_quiet_dogfood_reads_naive_control_plane_times_as_utc(self) -> None:
        self.assertAlmostEqual(gates.age_days({"recorded_at": "2026-12-07T12:00:00"}, NOW), 1.0)


if __name__ == "__main__":
    unittest.main()
