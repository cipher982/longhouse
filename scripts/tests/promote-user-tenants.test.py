#!/usr/bin/env python3
"""Contracts for the user-tenant promotion (scripts/ops/promote_user_tenants.py, promote-user-tenants.yml).

Fake receipts, control plane answers and deploys; nothing here talks to GitHub or a control plane.
"""

from __future__ import annotations

import importlib.util
import json
import re
import sys
import unittest
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from types import SimpleNamespace

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
SPEC = importlib.util.spec_from_file_location("promote_user_tenants", ROOT / "scripts" / "ops" / "promote_user_tenants.py")
assert SPEC and SPEC.loader
promote = importlib.util.module_from_spec(SPEC)
sys.modules["promote_user_tenants"] = promote
SPEC.loader.exec_module(promote)

SHA = "a" * 40
NOW = datetime(2026, 12, 6, 12, 0, tzinfo=timezone.utc)
RELEASE_RUN = {"path": ".github/workflows/release.yml", "repository": {"full_name": promote.REPO}}


class FakeReceipt:
    def __init__(self, run_id: int, body: dict) -> None:
        self.run_id, self.attempt, self.body = run_id, 1, body

    def json(self, name: str) -> dict:
        assert name == "receipt.json"
        return self.body


class FakeStore:
    def __init__(self, receipts: dict[str, list[FakeReceipt]]) -> None:
        self.receipts = receipts

    def instances(self, kind: str, subject: str) -> list[FakeReceipt]:
        return self.receipts.get(kind, []) if subject == SHA else []


def gates(*, receipts=None, ci="success", deployments=None, served=SHA, runs=None, soak=24.0, runs_by_id=None, ancestor=True, max_per_day=2):
    receipts = receipts if receipts is not None else {
        "hosted-qa": [FakeReceipt(11, {"verdict": "passed"})],
        "engine-compat": [FakeReceipt(12, {"result": "passed"})],
        "canary": [FakeReceipt(13, {"verdict": "passed"})],
    }
    deployments = deployments if deployments is not None else [
        {"source_sha": SHA, "status": "success", "completed_at": (NOW - timedelta(hours=30)).isoformat()}
    ]
    runs_by_id = runs_by_id if runs_by_id is not None else {11: RELEASE_RUN, 12: RELEASE_RUN, 13: RELEASE_RUN}

    def github(*args: str):
        path = args[1]
        if "/actions/runs/" in path:
            return runs_by_id.get(int(path.rsplit("/", 1)[1]))
        if "promote-user-tenants.yml/runs" in path:
            return {"workflow_runs": runs or []}
        raise AssertionError(path)

    original = promote.plan.ci_state
    promote.plan.ci_state = lambda sha: ci
    try:
        return promote.check_gates(
            SHA, soak_hours=soak, max_per_day=max_per_day, current_run_id=999, now=NOW, store=FakeStore(receipts), github=github,
            deployments=lambda: deployments, served=lambda: served, is_ancestor=lambda a, b: ancestor,
        )
    finally:
        promote.plan.ci_state = original


class GateTests(unittest.TestCase):
    def test_a_fully_qualified_soaked_commit_may_be_promoted(self) -> None:
        self.assertEqual(gates(), [])

    def test_red_or_pending_ci_refuses(self) -> None:
        self.assertTrue(any("CI is not green" in p for p in gates(ci="pending")))

    def test_missing_or_unpassed_receipts_refuse_and_name_the_command(self) -> None:
        problems = gates(receipts={"hosted-qa": [FakeReceipt(11, {"verdict": "superseded"})], "engine-compat": [FakeReceipt(12, {"result": "skipped"})]})
        self.assertTrue(any("Hosted Live QA" in p and "-f qa=true" in p for p in problems))
        self.assertTrue(any("engine-compat" in p and "-f engine_compat=true" in p and "skipped" in p for p in problems))
        self.assertEqual(len(gates(receipts={})), 3)

    def test_the_canary_deploy_and_smoke_receipt_is_required_and_must_have_passed(self) -> None:
        both = {"hosted-qa": [FakeReceipt(11, {"verdict": "passed"})], "engine-compat": [FakeReceipt(12, {"result": "passed"})]}
        missing = gates(receipts=both)
        self.assertEqual(len(missing), 1)
        self.assertIn("no passed canary deploy and smoke receipt", missing[0])
        self.assertIn("gh workflow run release.yml -f sha=" + SHA, missing[0])
        failed = gates(receipts={**both, "canary": [FakeReceipt(13, {"verdict": "failed"})]})
        self.assertTrue(any("canary" in p for p in failed))
        # A passing Hosted Live QA does not stand in for the canary, and the other way round.
        only_canary = gates(receipts={"canary": [FakeReceipt(13, {"verdict": "passed"})], "engine-compat": [FakeReceipt(12, {"result": "passed"})]})
        self.assertTrue(any("Hosted Live QA" in p for p in only_canary))

    def test_a_receipt_not_stamped_by_a_release_run_does_not_count(self) -> None:
        foreign = {"path": ".github/workflows/other.yml", "repository": {"full_name": promote.REPO}}
        forked = {"path": ".github/workflows/release.yml", "repository": {"full_name": "someone/else"}}
        self.assertEqual(len(gates(runs_by_id={11: foreign, 12: forked, 13: foreign})), 3)
        self.assertEqual(len(gates(runs_by_id={})), 3)

    def test_an_older_passing_receipt_is_not_used_when_the_newest_release_stamped_one_failed(self) -> None:
        receipts = {
            "hosted-qa": [FakeReceipt(21, {"verdict": "superseded"}), FakeReceipt(11, {"verdict": "passed"})],
            "engine-compat": [FakeReceipt(12, {"result": "passed"})],
            "canary": [FakeReceipt(13, {"verdict": "passed"})],
        }
        # Newest first: the superseded verdict is the one that counts.
        self.assertTrue(any("Hosted Live QA" in p for p in gates(receipts=receipts, runs_by_id={11: RELEASE_RUN, 12: RELEASE_RUN, 21: RELEASE_RUN})))

    def test_the_soak_is_measured_from_the_first_successful_dogfood_deployment(self) -> None:
        young = [{"source_sha": SHA, "status": "success", "completed_at": (NOW - timedelta(hours=3)).isoformat()}]
        self.assertTrue(any("3.0 h of the 24 h soak" in p for p in gates(deployments=young)))
        self.assertEqual(gates(deployments=young, soak=2), [])
        failed = [{"source_sha": SHA, "status": "failed", "completed_at": (NOW - timedelta(hours=90)).isoformat()}]
        self.assertTrue(any("no successful deployment" in p for p in gates(deployments=failed)))
        self.assertTrue(any("no successful deployment" in p for p in gates(deployments=[])))

    def test_dogfood_must_still_serve_the_commit_or_a_descendant(self) -> None:
        self.assertTrue(any("does not contain" in p for p in gates(served="b" * 40, ancestor=False)))
        self.assertEqual(gates(served="b" * 40, ancestor=True), [])
        self.assertTrue(any("cannot read" in p for p in gates(served=None)))

    def test_the_daily_limit_counts_real_runs_only(self) -> None:
        def run(run_id: int, hours_ago: float, title: str = "Promote x to production", conclusion: str = "success") -> dict:
            return {"id": run_id, "display_title": title, "conclusion": conclusion, "created_at": (NOW - timedelta(hours=hours_ago)).isoformat()}

        real = [run(1, 2), run(2, 5)]
        self.assertTrue(any("2 promotion runs" in p for p in gates(runs=real)))
        # A dry run, a cancelled run, this run and a run older than a day restart nothing.
        harmless = [run(3, 1, "Promote x to production (dry run)"), run(4, 1, conclusion="cancelled"), run(999, 0), run(5, 25)]
        self.assertEqual(gates(runs=harmless + [run(1, 2)]), [])


class RolloutTests(unittest.TestCase):
    TENANTS = [{"id": i, "subdomain": f"t{i}", "status": "active"} for i in range(1, 6)]

    def test_tenants_move_in_batches_and_every_one_is_health_checked(self) -> None:
        events: list[str] = []
        moved, failed = promote.roll(
            self.TENANTS, batch_size=2,
            deploy=lambda s: events.append(f"deploy {s}") or True,
            healthy=lambda t: events.append(f"health {t['subdomain']}") or True, log=lambda _: None,
        )
        self.assertEqual((moved, failed), (["t1", "t2", "t3", "t4", "t5"], []))
        self.assertEqual(events[:4], ["deploy t1", "health t1", "deploy t2", "health t2"])

    def test_the_first_failed_deploy_stops_everything_after_its_batch(self) -> None:
        deployed: list[str] = []

        def deploy(subdomain: str) -> bool:
            deployed.append(subdomain)
            return subdomain != "t3"

        moved, failed = promote.roll(self.TENANTS, batch_size=2, deploy=deploy, healthy=lambda t: True, log=lambda _: None)
        self.assertEqual(failed, ["t3"])
        self.assertEqual(moved, ["t1", "t2", "t4"])
        self.assertNotIn("t5", deployed)

    def test_a_failed_health_check_counts_as_a_failure(self) -> None:
        moved, failed = promote.roll(self.TENANTS, batch_size=1, deploy=lambda s: True, healthy=lambda t: t["subdomain"] != "t2", log=lambda _: None)
        self.assertEqual((moved, failed), (["t1"], ["t2"]))

    def test_dogfood_demo_and_inactive_tenants_are_never_selected(self) -> None:
        instances = [
            {"id": 1, "subdomain": "david010", "status": "active"},
            {"id": 2, "subdomain": "demo", "status": "active", "runtime_mode": "demo"},
            {"id": 3, "subdomain": "gone", "status": "deprovisioned"},
            {"id": 5, "subdomain": "late", "status": "active"},
            {"id": 4, "subdomain": "real", "status": "active"},
        ]
        chosen = promote.select_tenants(instances, ring="production", excluded={"david010"}, allowed=set())
        self.assertEqual([t["subdomain"] for t in chosen], ["real", "late"])
        qa = promote.select_tenants(instances, ring="canary", excluded={"david010"}, allowed={"late"})
        self.assertEqual([t["subdomain"] for t in qa], ["late"])


class DefaultPointerTests(unittest.TestCase):
    def move(self, status: int = 200, body: dict | None = None):
        sent: list = []

        def post(path: str, payload: dict, key: str):
            sent.append((path, payload, key))
            return status, body if body is not None else {"status": "success"}

        image = "ghcr.io/cipher982/longhouse-runtime@sha256:" + "b" * 64
        result = promote.move_default_pointer(SHA, post=post, resolve=lambda sha: image, run_id="7", attempt="1", run_number=9)
        return result, sent, image

    def test_a_pointer_only_production_promotion_of_the_promoted_digest_is_sent(self) -> None:
        result, sent, image = self.move()
        self.assertEqual(result, image)
        path, payload, replay_name = sent[0]
        self.assertEqual(path, "/api/deployments")
        self.assertEqual(payload["image"], image)
        self.assertIs(payload["production_promotion"], True)
        self.assertIs(payload["ready"], True)
        self.assertEqual(payload["target_subdomains"], [], "an explicit empty selection is what makes it pointer-only")
        self.assertEqual(payload["source_sha"], SHA)
        self.assertEqual(replay_name, "promote-7-1-default-pointer")

    def test_a_refusal_from_the_control_plane_fails_the_run(self) -> None:
        with self.assertRaises(RuntimeError) as caught:
            self.move(status=409, body={"detail": "soak"})
        self.assertIn("409", str(caught.exception))

    def test_only_a_fully_moved_production_rollout_moves_the_pointer(self) -> None:
        source = (ROOT / "scripts/ops/promote_user_tenants.py").read_text(encoding="utf-8")
        body = source.split("def cmd_roll", 1)[1]
        self.assertIn('moves_default = args.ring == "production"', body)
        self.assertIn("if not failed and moves_default:", body)
        # The tenants' outcome is on record before the pointer is attempted.
        self.assertLess(body.index('print("\\n".join(lines))'), body.index("move_default_pointer("))
        # A dry run returns before anything is sent.
        self.assertLess(body.index("if args.dry_run:"), body.index("move_default_pointer("))


class WorkflowTests(unittest.TestCase):
    promote_yml = (ROOT / ".github/workflows/promote-user-tenants.yml").read_text(encoding="utf-8")
    release_yml = (ROOT / ".github/workflows/release.yml").read_text(encoding="utf-8")

    def test_promotion_is_manual_only_and_dry_by_default(self) -> None:
        on_block = self.promote_yml.split("\non:\n", 1)[1].split("\npermissions:", 1)[0]
        self.assertIn("workflow_dispatch:", on_block)
        self.assertNotRegex(on_block, r"\n  (push|pull_request|schedule|workflow_run):")
        self.assertRegex(on_block, r"dry_run:\n(?:.*\n)*?\s+default: true")

    def test_gates_run_before_anything_deploys(self) -> None:
        self.assertRegex(self.promote_yml, r"promote:\n(?:.*\n)*?    needs: gates")
        self.assertIn("promote_user_tenants.py gates", self.promote_yml)
        self.assertIn("promote_user_tenants.py", self.promote_yml.split("promote:\n    name", 1)[1])

    def test_release_never_deploys_user_tenants_and_records_both_receipts(self) -> None:
        self.assertIn("ci_receipts.py put engine-compat", self.release_yml)
        self.assertIn("ci_receipts.py put hosted-qa", self.release_yml)
        self.assertIn("ci_receipts.py put canary", self.release_yml)
        self.assertNotIn("promote_user_tenants", self.release_yml)
        engine_job = self.release_yml.split("\n  engine-compat:\n", 1)[1].split("\n  # The fast lane", 1)[0]
        self.assertIn("make engine-compat", engine_job)
        # Required for a promotion, not for dogfood: no deploy job waits for it.
        for job in re.findall(r"\n  (dogfood[\w-]*|canary):\n(?:.*\n)*?    needs: (.*)", self.release_yml):
            self.assertNotIn("engine-compat", job[1])

    def test_the_canary_ring_resolves_the_one_canary_tenant_and_no_qa_tenant_remains(self) -> None:
        self.assertIn("canary_tenant.py resolve", self.promote_yml)
        self.assertNotIn("HOSTED_QA_SUBDOMAIN", self.promote_yml)
        self.assertIn("options: [production, canary]", self.promote_yml)

    def test_the_run_name_marks_dry_runs_the_daily_limit_ignores(self) -> None:
        self.assertIn("(dry run)", self.promote_yml)
        self.assertIn('"dry run"', (ROOT / "scripts/ops/promote_user_tenants.py").read_text(encoding="utf-8"))


if __name__ == "__main__":
    unittest.main()
