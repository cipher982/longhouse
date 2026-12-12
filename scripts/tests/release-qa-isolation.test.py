#!/usr/bin/env python3
"""The Release workflow's canary and QA share one tenant, and nothing else may deploy to it meanwhile.

Hosted Live QA once ran on a canary every push redeployed, and 19 of 100 runs failed because a newer commit
replaced it mid-run; the fix (2026-09-30) was a second tenant. Since releases are serialized (one at a time, never
cancelled) that reason is gone, and the two tenants are one again (2026-12-06). What keeps it safe is a property of the
workflow, not of any script: QA runs only after the canary job of the same release, deploys the commit under test
itself, and a running release is never cancelled; the nightly, which runs outside the release group, gets a tenant of
its own. A refactor that lets QA start beside the canary, shares the tenant with the nightly, or lets a running release
be cancelled, brings the failures back without breaking any other test, so it is pinned here, together with the dogfood
gate order, the canary's self-heal and the schema_now confirmation.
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

    def test_qa_runs_after_the_canary_on_the_one_canary_tenant(self) -> None:
        self.assertIn("needs: [plan, build, canary]", QA)
        self.assertIn("needs.canary.result == 'success'", QA)
        for retired in ("HOSTED_QA_SUBDOMAIN", "HOSTED_QA_RUNTIME_TOKEN", "HOSTED_QA_TELEMETRY_TOKEN", "HOSTED_CANARY_RUNTIME_TOKEN"):
            self.assertNotIn(retired, WORKFLOW)
        self.assertIn("canary_tenant.py resolve", QA)
        # The token reaches SMOKE_RUNTIME_TOKEN through --also: a step cannot read what it just exported to GITHUB_ENV.
        self.assertIn("--github-env LONGHOUSE_MACHINE_TOKEN --also SMOKE_RUNTIME_TOKEN", QA)
        self.assertNotIn('echo "SMOKE_RUNTIME_TOKEN=$LONGHOUSE_MACHINE_TOKEN"', WORKFLOW)
        self.assertIn("canary_tenant.py revoke", QA)
        self.assertIn("uses: ./.qa-tools/.github/actions/hosted-live-qa", QA)
        self.assertIn("source_workflow: Release", QA)
        # The action only ever runs on a test tenant of the canary control plane.
        self.assertIn("release-canary-*|rh-*) ;;", ACTION)
        self.assertNotIn("DEPLOY_CANARY_SUBDOMAIN", ACTION)

    def test_a_qa_or_canary_failure_raises_an_ops_alert(self) -> None:
        self.assertIn("--check release_qa", QA)
        self.assertIn("--check release_canary", job("canary"))
        self.assertRegex(QA, r"Report a QA failure\n\s+if: failure\(\)")
        self.assertRegex(job("canary"), r"Report a canary failure\n\s+if: failure\(\)")

    def test_the_canary_job_never_targets_dogfood_and_resolves_its_tenant(self) -> None:
        canary = job("canary")
        self.assertIn("canary_tenant.py resolve", canary)
        self.assertNotIn("LONGHOUSE_DEFAULT_SUBDOMAIN", canary)
        self.assertNotIn("control.longhouse.ai", canary)
        self.assertIn("HOSTED_CANARY_CONTROL_PLANE_URL", canary)
        tool = (ROOT / "scripts" / "ops" / "canary_tenant.py").read_text(encoding="utf-8")
        self.assertIn("david010", tool.split("NEVER = ", 1)[1].split("\n", 1)[0])
        self.assertIn('TEST_TENANT = re.compile(r"^(release-canary-[a-z0-9-]+|rh-[a-z0-9-]+)$")', tool)

    def test_the_canary_heals_once_and_only_after_recording_why(self) -> None:
        canary = job("canary")
        names = step_names(canary)
        deploy = names.index("Deploy the exact image")
        heal = names.index("Replace the canary tenant after an infrastructure failure")
        retry = names.index("Deploy the exact image on the new tenant (the one retry)")
        smoke = names.index("Smoke")
        self.assertLess(deploy, heal)
        self.assertLess(heal, retry)
        self.assertLess(retry, smoke)
        # The first deploy may fail without failing the job; the heal decides, and a failed heal fails the job.
        self.assertRegex(canary, r"id: deploy\n\s+continue-on-error: true")
        self.assertIn("if: steps.deploy.outcome == 'failure'", canary)
        self.assertIn("if: steps.heal.outcome == 'success'", canary)
        # Exactly one retry: the retry step has no continue-on-error, so its failure is the job's.
        retry_block = canary.split("id: redeploy", 1)[1].split("      # Each job mints", 1)[0]
        self.assertNotIn("continue-on-error", retry_block)
        self.assertIn("-canary-healed", retry_block)
        # The smoke runs only after a deploy that worked, never after a failed heal.
        self.assertIn("steps.deploy.outcome == 'success' || steps.redeploy.outcome == 'success'", canary)
        # The evidence step and the alert are in the tool the heal step calls.
        tool = (ROOT / "scripts" / "ops" / "canary_tenant.py").read_text(encoding="utf-8")
        heal_fn = tool.split("def heal(", 1)[1].split("# --- command line", 1)[0]
        self.assertLess(heal_fn.index("summary("), heal_fn.index("raise_alert(args)"))
        self.assertLess(heal_fn.index("raise_alert(args)"), heal_fn.index('create("release-canary")'))
        self.assertLess(heal_fn.index('create("release-canary")'), heal_fn.index("deprovision(name"))
        self.assertIn("startswith(CANARY_PREFIX)", heal_fn)

    def test_the_canary_records_a_receipt_the_promotion_reads(self) -> None:
        canary = job("canary")
        self.assertIn("ci_receipts.py put canary", canary)
        self.assertIn("longhouse.canary-deploy.v1", canary)
        self.assertIn("job.status == 'success' && 'passed' || 'failed'", canary)

    def test_the_nightly_gets_its_own_disposable_tenant_and_never_the_canary(self) -> None:
        nightly = (ROOT / ".github" / "workflows" / "provider-nightly.yml").read_text(encoding="utf-8")
        qa = re.search(r"^  hosted-live-qa:\n((?:    .*\n|\n)+)", nightly, re.MULTILINE).group(1)
        self.assertIn("canary_tenant.py create --prefix rh", qa)
        self.assertIn("canary_tenant.py deprovision", qa)
        self.assertRegex(qa, r"Deprovision this run's tenant\n\s+if: always\(\)")
        self.assertIn("env.CREATED_TENANT", qa)
        self.assertIn("--github-env LONGHOUSE_MACHINE_TOKEN --also SMOKE_RUNTIME_TOKEN", qa)
        self.assertNotIn("HOSTED_CANARY_SUBDOMAIN", qa)
        self.assertNotIn("HOSTED_QA", nightly)

    def test_schema_now_needs_todays_date_as_a_second_input(self) -> None:
        # The plan's refusal itself is tested in release-plan.test.py; this pins the wiring: the dispatch form
        # asks for the date, the plan step receives it, and the command the ship skill documents supplies it.
        inputs = re.search(r"^  workflow_dispatch:\n    inputs:\n((?:      .*\n|\n)+)", WORKFLOW, re.MULTILINE)
        assert inputs, "release.yml has no workflow_dispatch inputs"
        self.assertRegex(inputs.group(1), r"(?m)^      schema_now_confirm:$")
        self.assertRegex(WORKFLOW, r"SCHEMA_NOW_CONFIRM: \$\{\{ inputs\.schema_now_confirm \}\}")
        self.assertRegex(WORKFLOW, r"--schema-now-confirm \"\$SCHEMA_NOW_CONFIRM\"")
        skill = (ROOT / ".agents" / "skills" / "zerg-ship" / "SKILL.md").read_text(encoding="utf-8")
        for command in re.findall(r"`(gh workflow run release\.yml[^`]*)`", skill):
            if "schema_now=true" in command:
                self.assertIn("-f schema_now_confirm=", command)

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

    def test_the_shipper_bench_builds_its_own_engine(self) -> None:
        # The runtime image carries only longhouse-normalizer, so the bench must not copy an engine out of it.
        bench = re.search(r"- name: Run hosted mixed live/archive shipper bench\n((?:      .*\n)+)", ACTION).group(1)
        self.assertNotIn("docker create", bench)
        self.assertNotIn("usr/local/bin/longhouse-engine", bench)
        self.assertNotIn("--engine-binary", bench)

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

    def test_receipts_are_stored_under_the_name_the_promote_gate_reads(self):
        # The store keeps a file under its own name and promote_user_tenants reads `receipt.json`.
        for kind in ("canary", "hosted-qa"):
            m = re.search(r"ci_receipts\.py put " + kind + r" \"\$SHA\" (\S+)", WORKFLOW)
            self.assertIsNotNone(m, kind)
            self.assertTrue(m.group(1).strip('"').endswith("/receipt.json"), m.group(1))

    def test_canary_qa_and_nightly_mint_rs256_browser_sessions(self) -> None:
        self.assertIn("canary_tenant.py mint-browser-session", job("canary"))
        self.assertIn("SMOKE_BROWSER_SESSION_TOKEN", job("canary"))
        self.assertIn("canary_tenant.py mint-browser-session", QA)
        self.assertIn("SMOKE_BROWSER_SESSION_TOKEN", ACTION)
        nightly = (ROOT / ".github" / "workflows" / "provider-nightly.yml").read_text(encoding="utf-8")
        self.assertIn("canary_tenant.py mint-browser-session", nightly)
        self.assertIn("SMOKE_BROWSER_SESSION_TOKEN", nightly)


if __name__ == "__main__":
    unittest.main()
