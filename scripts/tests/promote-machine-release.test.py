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


def release(tag: str, *, pre: bool, draft: bool = False, built_hours_ago: float | None = 30,
            published_hours_ago: float = 40) -> dict:
    assets = []
    if built_hours_ago is not None:
        assets = [{"name": promote.COMPLETE_MARKER, "createdAt": (NOW - timedelta(hours=built_hours_ago)).isoformat()}]
    return {"tagName": tag, "isPrerelease": pre, "isDraft": draft,
            "publishedAt": (NOW - timedelta(hours=published_hours_ago)).isoformat(), "assets": assets}


def machine(name: str, *, status="healthy", stale=False, age=60, update=None) -> dict:
    return {"machine": {"machine_name": name, "device_id": name},
            "sync": {"status": status, "status_reason": "ok", "stale": stale, "report_age_seconds": age, "update": update}}


DEV_UPDATE = {"policy": "apply", "installed_version": "0.1.94", "blocked_reason": "non_release_build"}


class PickCandidate(unittest.TestCase):
    def test_the_newest_prerelease_newer_than_stable(self):
        chosen, _ = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.96", pre=True), release("v0.1.97", pre=True)])
        self.assertEqual(chosen["tagName"], "v0.1.97")

    def test_the_newest_that_has_soaked_when_a_newer_one_is_still_soaking(self):
        # Cut Release runs nightly, so the newest prerelease is almost never a day old; it must not block the last one
        # that is (releases/latest sat on v0.1.95 for days behind v0.1.97 to v0.1.100).
        releases = [release("v0.1.95", pre=False), release("v0.1.97", pre=True, built_hours_ago=60),
                    release("v0.1.99", pre=True, built_hours_ago=27), release("v0.1.100", pre=True, built_hours_ago=6)]
        chosen, _ = promote.pick_candidate(releases, now=NOW, soak_hours=24)
        self.assertEqual(chosen["tagName"], "v0.1.99")

    def test_the_newest_when_none_has_soaked_so_the_plan_says_which_one_waits(self):
        releases = [release("v0.1.95", pre=False), release("v0.1.99", pre=True, built_hours_ago=20),
                    release("v0.1.100", pre=True, built_hours_ago=6, published_hours_ago=6)]
        chosen, _ = promote.pick_candidate(releases, now=NOW, soak_hours=24)
        self.assertEqual(chosen["tagName"], "v0.1.100")

    def test_a_named_version_is_taken_even_when_a_newer_one_has_soaked(self):
        releases = [release("v0.1.95", pre=False), release("v0.1.98", pre=True, built_hours_ago=6, published_hours_ago=6),
                    release("v0.1.99", pre=True, built_hours_ago=40)]
        chosen, _ = promote.pick_candidate(releases, "v0.1.98", now=NOW, soak_hours=24)
        self.assertEqual(chosen["tagName"], "v0.1.98")

    def test_a_prerelease_older_than_stable_was_superseded(self):
        chosen, why = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.94", pre=True)])
        self.assertIsNone(chosen)
        self.assertIn("no prerelease", why)

    def test_drafts_and_odd_tags_are_never_candidates(self):
        chosen, _ = promote.pick_candidate([release("v0.1.96", pre=True, draft=True), release("nightly", pre=True)])
        self.assertIsNone(chosen)

    def test_a_version_without_the_v_is_the_same_version(self):
        chosen, _ = promote.pick_candidate([release("v0.1.95", pre=False), release("v0.1.96", pre=True)], "0.1.96")
        self.assertEqual(chosen["tagName"], "v0.1.96")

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

    def test_a_release_published_after_it_was_built_soaks_from_publication(self):
        # Cut Release builds a draft and publishes it once complete: the draft hours do not count.
        self.assertTrue(promote.soak_problems(release("v1.0.1", pre=True, built_hours_ago=30, published_hours_ago=3), NOW, 24))
        self.assertEqual(promote.soak_problems(release("v1.0.1", pre=True, built_hours_ago=30, published_hours_ago=25), NOW, 24), [])

    def test_a_draft_has_not_started_soaking(self):
        (problem,) = promote.soak_problems(release("v1.0.1", pre=True, draft=True), NOW, 24)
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

    def test_a_sleeping_dev_machine_does_not_hold_when_another_reports(self):
        asleep = machine("cinder", status="offline", stale=True, age=9999, update=DEV_UPDATE)
        awake = machine("cube-ws", update=DEV_UPDATE)
        self.assertEqual(self.problems([asleep, awake], names=("cinder", "cube-ws")), [])
        broken = machine("cube-ws", status="broken", update=DEV_UPDATE)
        self.assertTrue(self.problems([asleep, broken], names=("cinder", "cube-ws")))

    def test_an_up_to_date_dev_build_is_known_by_its_version(self):
        # What a sleeping laptop on a current dev build really reported on 2026-12-21: nothing is blocked.
        current = {"policy": "apply", "installed_version": "0.1.96", "blocked_reason": None, "last_error": None}
        asleep = machine("cinder", status="offline", stale=True, age=9999, update=current)
        asleep["sync"]["engine_version"] = "0.1.96-dev+9a623a6d"
        awake = machine("cube-ws", update=DEV_UPDATE)
        self.assertEqual(self.problems([asleep, awake], names=("cinder", "cube-ws")), [])
        asleep["sync"]["engine_version"] = "0.1.96"
        self.assertTrue(self.problems([asleep, awake], names=("cinder", "cube-ws")))

    def test_a_sleeping_dev_machine_still_holds_for_its_pin_or_update_error(self):
        awake = machine("cube-ws", update=DEV_UPDATE)
        for change in ({"pinned_version": "0.1.94"}, {"last_error": "download failed"}):
            asleep = machine("cinder", status="offline", stale=True, age=9999, update={**DEV_UPDATE, **change})
            self.assertTrue(self.problems([asleep, awake], names=("cinder", "cube-ws")))

    def test_every_machine_silent_holds(self):
        asleep = [machine(name, status="offline", stale=True, age=9999, update=DEV_UPDATE) for name in ("cinder", "cube-ws")]
        problems = self.problems(asleep, names=("cinder", "cube-ws"))
        self.assertTrue(any("no candidate machine is reporting" in p for p in problems))

    def test_a_machine_that_went_dark_after_taking_the_candidate_holds(self):
        took = {"policy": "apply", "installed_version": "0.1.96", "blocked_reason": None}
        dark = machine("cinder", status="offline", stale=True, age=9999, update=took)
        self.assertTrue(self.problems([dark, machine("cube-ws", update=DEV_UPDATE)], names=("cinder", "cube-ws")))

    def test_an_update_error_holds(self):
        self.assertTrue(any("update error" in p for p in self.problems([machine("cinder", update={**DEV_UPDATE, "last_error": "download failed"})])))

    def test_a_pin_below_the_candidate_is_a_rollback_and_holds(self):
        self.assertTrue(any("rollback" in p for p in self.problems([machine("cinder", update={**DEV_UPDATE, "pinned_version": "0.1.94"})])))

    def test_a_release_build_must_have_taken_the_candidate(self):
        held = {"policy": "apply", "installed_version": "0.1.95", "blocked_reason": None}
        took = {"policy": "apply", "installed_version": "0.1.96", "blocked_reason": None}
        self.assertTrue(any("has not taken" in p for p in self.problems([machine("cinder", update=held)])))
        self.assertEqual(self.problems([machine("cinder", update=took)]), [])

    def test_a_release_build_that_cannot_apply_says_why(self):
        notify = {"policy": "notify", "installed_version": "0.1.95", "blocked_reason": "policy_notify"}
        (problem,) = self.problems([machine("cinder", update=notify)])
        self.assertIn("policy_notify", problem)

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

    def test_divergent_lines_never_fall_back_to_the_newest_server(self):
        self.assertIsNone(promote.oldest_server(["a", "b"], lambda x, y: False))

    def test_a_server_that_cannot_be_read_refuses_instead_of_dropping_out(self):
        tenants = {"instances": [{"status": "active", "subdomain": "alice", "runtime_mode": "hosted"},
                                 {"status": "active", "subdomain": "demo1", "runtime_mode": "demo"}]}
        reads = {promote.plan.HEALTH_URL: "a" * 40}
        env = {"PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN": "x"}
        with self.assertRaises(promote.Refused) as raised:
            promote.serving_shas(env, reads.get, lambda path: tenants)
        self.assertIn("alice", str(raised.exception))
        reads["https://alice.longhouse.ai/api/health"] = "b" * 40
        self.assertEqual(promote.serving_shas(env, reads.get, lambda path: tenants), ["a" * 40, "b" * 40])
        self.assertEqual(promote.serving_shas({}, reads.get, lambda path: tenants), ["a" * 40])
        with self.assertRaises(promote.Refused):
            promote.serving_shas({}, lambda url: None, lambda path: tenants)


class Bytes(unittest.TestCase):
    RECEIPT = {"engine": {"asset": "longhouse-engine-linux-x64", "engine_sha256": "e" * 64}, "facade_sha256": "f" * 64}
    MANIFEST = f"{'e' * 64}  longhouse-engine-linux-x64\n{'f' * 64}  longhouse-linux-x64\n{'0' * 64}  other\n"

    def test_the_release_still_holds_the_tested_bytes(self):
        self.assertEqual(promote.bytes_problems(self.RECEIPT, self.MANIFEST), [])

    def test_a_replaced_asset_blocks(self):
        swapped = self.MANIFEST.replace("e" * 64, "9" * 64)
        self.assertTrue(any("longhouse-engine-linux-x64" in p for p in promote.bytes_problems(self.RECEIPT, swapped)))

    def test_an_unreadable_manifest_blocks(self):
        self.assertTrue(promote.bytes_problems(self.RECEIPT, None))


class Upgrade(unittest.TestCase):
    GOOD = {"result": "passed", "kind": "machine-upgrade", "to_tag": "v0.1.96", "from_tag": "v0.1.95", "source_sha": SHA, "restart_mode": "automatic"}
    BYTES = {
        "linux": {"engine": {"asset": "longhouse-engine-linux-x64", "engine_sha256": "e" * 64}, "facade_sha256": "f" * 64},
        "macos": {"engine": {"asset": "longhouse-engine-darwin-arm64", "engine_sha256": "d" * 64}, "facade_sha256": "c" * 64},
    }
    MAC_MANIFEST = f"{'d' * 64}  longhouse-engine-darwin-arm64\n{'c' * 64}  longhouse-darwin-arm64\n"
    MANIFEST = Bytes.MANIFEST + MAC_MANIFEST

    def receipts(self, **over):
        return {p: {**self.GOOD, "platform": p, **self.BYTES[p], **over} for p in ("linux", "macos")}

    def problems(self, receipts, checksums=None):
        return promote.upgrade_problems(receipts, "v0.1.96", SHA, self.MANIFEST if checksums is None else checksums)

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
        return promote.upgrade_receipts("v0.1.96", SHA, store=store, github=github)

    RUN = {"path": promote.UPGRADE_WORKFLOW_PATH, "head_branch": "v0.1.96", "repository": {"full_name": promote.REPO}}

    def test_a_run_of_the_upgrade_workflow_on_the_release_tag_or_main_counts(self):
        for branch in ("v0.1.96", "main"):
            found = self.lookup({"1": {**self.RUN, "head_branch": branch}})
            self.assertTrue(all(found.values()))

    def test_another_workflow_branch_or_repository_does_not_count(self):
        for bad in ({"path": promote.WORKFLOW_PATH}, {"head_branch": "some-branch"}, {"head_branch": "v0.1.95"},
                    {"repository": {"full_name": "someone/fork"}}):
            found = self.lookup({"1": {**self.RUN, **bad}})
            self.assertEqual(found, {"linux": None, "macos": None})

    def test_a_later_failed_run_does_not_hide_an_earlier_pass(self):
        kind = "machine-upgrade-linux"
        store = self.Store({kind: [self.Stored(2, {"result": "failed"}), self.Stored(1, {"result": "passed"})]})
        found = promote.upgrade_receipts("v0.1.96", SHA, store=store, github=lambda *a: self.RUN)
        self.assertEqual(found["linux"]["result"], "passed")
        only_failed = self.Store({kind: [self.Stored(2, {"result": "failed", "reason": "x"})]})
        found = promote.upgrade_receipts("v0.1.96", SHA, store=only_failed, github=lambda *a: self.RUN)
        self.assertEqual(found["linux"]["reason"], "x")

    def test_a_platform_without_a_receipt_is_none(self):
        found = self.lookup({"1": self.RUN}, kinds=("machine-upgrade-linux",))
        self.assertIsNone(found["macos"])
        self.assertIsNotNone(found["linux"])


class Gate(unittest.TestCase):
    def gate(self, **over):
        args = dict(sha=SHA, now=NOW, soak_hours=24, receipt=Compat.GOOD, server_sha=OLD_SERVER, checksums=None,
                    upgrades={p: {**Upgrade.GOOD, "platform": p, **Upgrade.BYTES[p]} for p in ("linux", "macos")},
                    summary={"machines": [machine("cinder", update=DEV_UPDATE)]}, candidate_machines={"cinder"})
        args.update(over)
        return promote.gate(release("v0.1.96", pre=True), **args)

    GOOD = {**Compat.GOOD, **Bytes.RECEIPT}
    def test_everything_holding_promotes(self):
        self.assertEqual(self.gate(receipt=self.GOOD, checksums=Upgrade.MANIFEST), [])

    def test_each_gate_alone_blocks(self):
        ok = dict(receipt=self.GOOD, checksums=Upgrade.MANIFEST)
        self.assertTrue(self.gate(**{**ok, "upgrades": None}))
        self.assertTrue(self.gate(**{**ok, "soak_hours": 48}))
        self.assertTrue(self.gate(**{**ok, "receipt": None}))
        self.assertTrue(self.gate(**{**ok, "summary": None}))

    def test_replaced_bytes_block_even_when_everything_else_holds(self):
        self.assertTrue(self.gate(receipt=self.GOOD, checksums=Upgrade.MANIFEST.replace("f" * 64, "9" * 64)))
        self.assertTrue(self.gate(receipt=self.GOOD, checksums=None))

    def test_the_override_replaces_only_the_machine_signal(self):
        ok = dict(receipt=self.GOOD, checksums=Upgrade.MANIFEST)
        self.assertEqual(self.gate(summary=None, signal_override="laptop is off", **ok), [])
        self.assertTrue(self.gate(summary=None, signal_override="x", **{**ok, "receipt": None}))
        self.assertTrue(self.gate(summary=None, signal_override="x", soak_hours=48, **ok))


class Workflows(unittest.TestCase):
    def test_cut_release_publishes_a_prerelease(self):
        source = (ROOT / "scripts/ops/cut_release.py").read_text()
        self.assertIn('"--verify-tag", "--draft", "--prerelease"', source)

    def test_the_final_readiness_check_names_the_prerelease_instead_of_asking_for_latest(self):
        text = (ROOT / ".github/workflows/cut-release.yml").read_text()
        self.assertIn('--release-tag "$VERSION"', text)
        readiness = (ROOT / "scripts/ops/launch-readiness.py").read_text()
        self.assertIn("def latest_release(repo: str, tag: str | None = None)", readiness)

    def test_only_the_promote_job_may_write_contents(self):
        text = (ROOT / ".github/workflows/promote-machine-release.yml").read_text()
        top, jobs = text.split("\njobs:\n", 1)
        self.assertNotIn("contents: write", top.split("\npermissions:\n", 1)[1].split("\n\n", 1)[0])
        self.assertEqual(jobs.count("contents: write"), 1)
        compat = jobs.split("\n  compat:\n", 1)[1].split("\n  promote:\n", 1)[0]
        self.assertNotIn("PRODUCTION_CONTROL_PLANE_ADMIN_TOKEN", compat)

    def test_the_upgrade_check_runs_on_both_platforms_and_writes_the_receipts_the_gate_reads(self):
        text = (ROOT / ".github/workflows/verify-machine-upgrade.yml").read_text()
        self.assertIn("ubuntu-latest", text)
        self.assertIn("macos-latest", text)
        self.assertIn('ci_receipts.py put "machine-upgrade-$platform"', text)
        self.assertIn("runs-on: ci-gate", text.split("\n  record:\n", 1)[1])  # the store is unreachable from hosted runners
        self.assertEqual(promote.UPGRADE_PLATFORMS, ("linux", "macos"))
        self.assertTrue(text.startswith("name: Verify Machine Upgrade"))
        self.assertTrue((ROOT / promote.UPGRADE_WORKFLOW_PATH).exists())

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

    def test_a_failed_run_records_a_failed_receipt_so_it_is_not_rerun_every_hour(self):
        import subprocess
        import tempfile
        with tempfile.TemporaryDirectory() as tmp:
            meta, out = Path(tmp) / "m.json", Path(tmp) / "r.json"
            meta.write_text(json.dumps(self.META))
            done = subprocess.run([sys.executable, str(ROOT / "scripts/qa/engine_compat_receipt.py"), "--metadata", str(meta),
                                   "--output", str(out), "--source-sha", SHA, "--server-sha", OLD_SERVER], capture_output=True, text=True)
            self.assertEqual(done.returncode, 1)
            receipt = json.loads(out.read_text())
        self.assertEqual((receipt["result"], receipt["direction"], receipt["server_sha"], receipt["source_sha"]),
                         ("failed", "new-engine-old-server", OLD_SERVER, SHA))
        self.assertTrue(promote.compat_is_current(receipt, SHA, OLD_SERVER, datetime.fromisoformat(receipt["recorded_at"].replace("Z", "+00:00"))))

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
