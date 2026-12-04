#!/usr/bin/env python3
"""The Release workflow's QA job runs on its own instance and holds it: the invariants that keep it isolated.

Hosted Live QA once ran on the canary every push redeployed, and 19 of 100 runs failed because a newer commit
replaced it mid-run. The fix is a property of the workflow, not of any script: QA targets a dedicated instance
no other job touches, deploys the commit under test there itself, and holds it for the whole run because one
release runs at a time and is never cancelled mid-run. A refactor that points QA back at the deploy canary, or
lets a running release be cancelled, brings the failures back without breaking any other test, so it is pinned
here, together with the dogfood gate order.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
WORKFLOW = (ROOT / ".github" / "workflows" / "release.yml").read_text(encoding="utf-8")


def block(text: str, header: str) -> str:
    """The indented block that follows a top-level `header:` line."""
    match = re.search(rf"^{re.escape(header)}:\n((?:[ \t]+.*\n|\n)+)", text, re.MULTILINE)
    assert match, f"no top-level {header}: block"
    return match.group(1)


def job(name: str) -> str:
    match = re.search(rf"^  {re.escape(name)}:\n((?:    .*\n|\n)+)", WORKFLOW, re.MULTILINE)
    assert match, f"no job {name}"
    return match.group(1)


def step_names(text: str) -> list[str]:
    return re.findall(r"^      - name: (.+)$", text, re.MULTILINE)


QA = job("qa")
# The steps live in a composite action that Release's qa job and the nightly both call.
ACTION = (ROOT / ".github" / "actions" / "hosted-live-qa" / "action.yml").read_text(encoding="utf-8")
ACTION_STEPS = re.findall(r"^    - name: (.+)$", ACTION, re.MULTILINE)
# Both dogfood lanes deploy through this action.
DEPLOY_ACTION = (ROOT / ".github" / "actions" / "deploy-dogfood" / "action.yml").read_text(encoding="utf-8")


class ReleaseWorkflowTests(unittest.TestCase):
    def test_a_running_release_is_never_cancelled(self) -> None:
        concurrency = block(WORKFLOW, "concurrency")
        self.assertRegex(concurrency, r"cancel-in-progress:\s*false")
        self.assertNotIn("github.sha", concurrency, "a group that varies per commit or run excludes nothing")
        self.assertNotIn("run_id", concurrency)

    def test_qa_targets_the_qa_instance_and_never_the_deploy_canary(self) -> None:
        self.assertRegex(QA, r"QA_INSTANCE_SUBDOMAIN: \$\{\{ vars\.HOSTED_QA_SUBDOMAIN \}\}")
        self.assertRegex(QA, r"SMOKE_RUNTIME_TOKEN: \$\{\{ secrets\.HOSTED_QA_RUNTIME_TOKEN \}\}")
        self.assertRegex(QA, r"LONGHOUSE_MACHINE_TOKEN: \$\{\{ secrets\.HOSTED_QA_RUNTIME_TOKEN \}\}")
        self.assertNotIn("HOSTED_CANARY_RUNTIME_TOKEN", QA)
        # The one legitimate mention of the deploy canary is the guard that refuses to run against it.
        mentions = re.findall(r".*HOSTED_CANARY_SUBDOMAIN.*", QA)
        self.assertEqual(len(mentions), 1, mentions)
        self.assertIn("DEPLOY_CANARY_SUBDOMAIN", mentions[0])
        self.assertIn('== "${DEPLOY_CANARY_SUBDOMAIN,,}"', ACTION)
        self.assertIn("uses: ./.qa-tools/.github/actions/hosted-live-qa", QA)
        self.assertIn("source_workflow: Release", QA)

    def test_the_canary_job_never_targets_dogfood_or_the_qa_instance(self) -> None:
        canary = job("canary")
        self.assertRegex(canary, r"INSTANCE_SUBDOMAIN: \$\{\{ vars\.HOSTED_CANARY_SUBDOMAIN \}\}")
        self.assertNotIn("LONGHOUSE_DEFAULT_SUBDOMAIN", canary)
        self.assertNotIn("HOSTED_QA_RUNTIME_TOKEN", canary)

    def test_qa_deploys_the_exact_commit_before_it_measures_anything(self) -> None:
        names = ACTION_STEPS
        deploy = names.index("Deploy the image under test to the QA instance")
        verify = names.index("Verify the QA instance serves the commit under test")
        qa = names.index("Run hosted live QA")
        self.assertLess(deploy, verify)
        self.assertLess(verify, qa)
        self.assertIn(".qa-tools/scripts/ops/runtime-deploy.sh", ACTION)
        # An older commit's run must use today's tooling.
        self.assertRegex(QA, r"ref: \$\{\{ github\.sha \}\}\n\s+path: \.qa-tools")
        self.assertIn("RUNTIME_SOURCE_SHA: ${{ inputs.sha }}", ACTION)
        self.assertIn("sha: ${{ needs.plan.outputs.sha }}", QA)

    def test_the_verdict_watches_the_run_s_own_deployment_to_the_qa_instance(self) -> None:
        self.assertIn("OWN_DEPLOYMENT: ${{ steps.deploy_qa.outputs.deployment_id }}", ACTION)
        self.assertIn('--subdomain "$QA_INSTANCE_SUBDOMAIN"', ACTION)
        self.assertIn("python3 .qa-tools/scripts/qa/hosted-qa-verdict.py", ACTION)

    def test_the_shipper_bench_runs_the_image_s_own_engine(self) -> None:
        # A cold cargo build here cost 5 of the 8 minutes of Hosted Live QA; the image already carries the engine.
        bench = re.search(r"- name: Run hosted mixed live/archive shipper bench\n((?:      .*\n)+)", ACTION).group(1)
        self.assertIn('docker create --platform linux/amd64 "$IMAGE_UNDER_TEST"', bench)
        self.assertIn("IMAGE_UNDER_TEST: ${{ inputs.image_ref }}", bench)
        self.assertIn('[[ "$commit" == "$EXPECTED_SHA" ]]', bench)
        self.assertIn('--engine-binary "$engine/longhouse-engine"', bench)
        self.assertNotIn("CARGO_PROFILE", bench)

    def test_the_bench_passes_engine_binary_only_to_tests_that_accept_it(self) -> None:
        # A rollback target older than d52ac3cab rejects the flag, which failed its QA gate.
        bench = re.search(r"- name: Run hosted mixed live/archive shipper bench\n((?:      .*\n)+)", ACTION).group(1)
        probe = "grep -q -- '\"--engine-binary\"' scripts/qa/test-isolation.py"
        self.assertIn(probe, bench)
        # The probe must keep finding today's flag, or the bench silently builds its own engine again.
        isolation = (ROOT / "scripts" / "qa" / "test-isolation.py").read_text(encoding="utf-8")
        self.assertIn('"--engine-binary"', isolation)

    def test_every_instance_step_reaches_the_verdict(self) -> None:
        # A step the verdict never hears about cannot fail the release; the render canary sat skipped this way.
        self.assertNotIn("render-canary", ACTION)
        # release.yml still maps LONGHOUSE_CANARY_TOKEN (now unread): editing a workflow file needs a
        # token with the `workflow` scope, so that dead line goes in a later workflow edit.
        self.assertNotIn("LONGHOUSE_CANARY_TOKEN", ACTION)
        for step_id in re.findall(r"^      id: (\w+)\n      continue-on-error: true", ACTION, re.MULTILINE):
            self.assertIn(f'--step "{step_id}=${{{{ steps.{step_id}.outcome }}}}"', ACTION)

    def test_the_fast_lane_waits_for_the_image_only_and_skips_schema_ranges(self) -> None:
        fast = re.search(r"^  dogfood:\n((?:    .*\n)+)", WORKFLOW, re.MULTILINE).group(1)
        self.assertIn("needs: [plan, build]", fast)
        self.assertIn("needs.plan.outputs.gated != 'true'", fast)
        self.assertNotIn("canary", fast.split("steps:")[0])
        self.assertNotIn("tt-commit", fast, "the fast lane never waits for Terminal Truth")

    def test_the_schema_lane_follows_the_canary_and_only_a_passed_qa_verdict(self) -> None:
        gated = re.search(r"^  dogfood-gated:\n((?:    .*\n)+)", WORKFLOW, re.MULTILINE).group(1)
        self.assertIn("needs: [plan, build, canary, qa]", gated)
        self.assertIn("needs.plan.outputs.gated == 'true'", gated)
        self.assertIn("needs.canary.result == 'success'", gated)
        self.assertIn("needs.qa.outputs.verdict == 'passed'", gated)
        self.assertIn("needs.qa.result == 'skipped'", gated)
        self.assertIn("tt-commit: ${{ needs.plan.outputs.tt_commit }}", gated)
        # Only a schema range asks for the recovery point, migration and restore path; a rollback does not.
        self.assertIn("schema-affecting: ${{ needs.plan.outputs.schema != '' && '1' || '0' }}", gated)
        fast = re.search(r"^  dogfood:\n((?:    .*\n)+)", WORKFLOW, re.MULTILINE).group(1)
        self.assertNotIn("schema-affecting", fast)
        self.assertIn("RUNTIME_SCHEMA_AFFECTING: ${{ inputs.schema-affecting }}", DEPLOY_ACTION)
        # A live-preview change waits for its Terminal Truth verdict before anything is deployed.
        names = re.findall(r"^    - name: (.+)$", DEPLOY_ACTION, re.MULTILINE)
        self.assertLess(names.index("Terminal Truth verdict"), names.index("Deploy the exact image"))
        self.assertLess(names.index("Health before"), names.index("Deploy the exact image"))

    def test_dogfood_is_only_ever_david010(self) -> None:
        for name in ("dogfood", "dogfood-gated"):
            lane = job(name)
            self.assertIn("uses: ./.github/actions/deploy-dogfood", lane)
            self.assertIn("INSTANCE_SUBDOMAIN: ${{ vars.LONGHOUSE_DEFAULT_SUBDOMAIN }}", lane)
        self.assertIn("david010) ;;", DEPLOY_ACTION)


if __name__ == "__main__":
    unittest.main()
