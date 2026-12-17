#!/usr/bin/env python3
"""release_plan.py: the dogfood gates the Release workflow keeps, against a real temporary git repo."""

from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from datetime import datetime, timezone
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
spec = importlib.util.spec_from_file_location("release_plan", ROOT / "scripts" / "ops" / "release_plan.py")
rp = importlib.util.module_from_spec(spec)
sys.modules["release_plan"] = rp
spec.loader.exec_module(rp)

OK = {"context": "longhouse/terminal-truth", "state": "success", "creator": {"login": "github-actions[bot]"}, "target_url": "u"}


class RepoFixture(unittest.TestCase):
    """A temporary repo with named commits, and dogfood serving `self.served`."""

    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.shas: dict[str, str] = {}

        def commit(name, *files):
            for f in files:
                (self.repo / f).parent.mkdir(parents=True, exist_ok=True)
                (self.repo / f).write_text(name)
            self.git("add", "-A")
            self.git("commit", "-q", "--allow-empty", "-m", name)
            self.shas[name] = self.git("rev-parse", "HEAD")

        self.git("init", "-q", "-b", "main")
        commit("base", "README.md")
        commit("docs", "docs/a.md")
        commit("web", "web/src/a.ts")
        commit("auth", "runtime-host/crates/longhouse-runtime/src/auth.rs")
        commit("terminal", "server/zerg/services/terminal_text.py")
        commit("schema", "runtime-host/crates/longhouse-catalogd/src/schema.rs")
        commit("plain-store", "runtime-host/crates/longhouse-catalogd/src/store.rs")
        (self.repo / "runtime-host/crates/longhouse-catalogd/src/store.rs").write_text('const FOO_PASS_GENERATION: &str = "foo-v1";\n')
        commit("generation")
        commit("engine-base", "engine/Cargo.toml", "engine/src/daemon/mod.rs", "engine/src/storage_v2_shipper/mod.rs")
        (self.repo / "engine/src/normalizer.rs").write_text("mod storage_v2_shipper;\nfn main() {}\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "normalizer root")
        self.shas["engine-base"] = self.git("rev-parse", "HEAD")
        commit("engine-tests", "engine/tests/a.rs", "engine/README.md")
        commit("engine-agent", "engine/src/daemon/mod.rs", "engine/src/codex_exec.rs")
        commit("engine-src", "engine/src/storage_v2_shipper/render.rs")
        commit("engine-manifest", "engine/Cargo.toml")
        patches = [
            mock.patch.object(rp, "ROOT", self.repo),
            mock.patch.object(rp, "FILTERS", ROOT / ".github" / "path-filters.yml"),
            mock.patch.object(rp, "ci_green", lambda sha: True),
            mock.patch.object(rp, "served_commit", lambda: self.served),
            mock.patch.object(rp, "window_open", lambda *a, **k: True),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)
        self.served = self.shas["base"]

    def git(self, *args):
        return subprocess.run(["git", "-C", str(self.repo), "-c", "user.name=t", "-c", "user.email=t@t", *args],
                              capture_output=True, text=True, check=True).stdout.strip()


class PlanTests(RepoFixture):
    def test_prepare_only_warms_the_newest_unserved_runtime_image(self):
        with mock.patch.object(rp, "main_head", return_value=self.shas["docs"]):
            self.assertFalse(rp.prepare_image(self.shas["docs"]))
        with mock.patch.object(rp, "main_head", return_value=self.shas["schema"]):
            self.assertFalse(rp.prepare_image(self.shas["web"]))
            self.assertTrue(rp.prepare_image(self.shas["schema"]))
            self.served = self.shas["schema"]
            self.assertFalse(rp.prepare_image(self.shas["schema"]))
            self.served = None
            self.assertFalse(rp.prepare_image(self.shas["schema"]))

    def test_a_fast_range_deploys_at_once_whatever_ci_says(self):
        self.served = self.shas["docs"]
        with mock.patch.object(rp, "ci_green", lambda sha: False), \
             mock.patch.object(rp, "ci_state", lambda sha: self.fail("a fast range never asks CI")):
            result = rp.plan(self.shas["web"], True, False)
        self.assertEqual((result["deploy"], result["gated"], result["schema"]), ("true", "false", ""))

    def test_red_ci_never_deploys_a_schema_range_or_a_release_by_hand(self):
        self.served = self.shas["terminal"]
        with mock.patch.object(rp, "ci_state", lambda sha: "failure"):
            schema = rp.plan(self.shas["schema"], True, False, wait_ci=600)
        self.assertEqual((schema["deploy"], schema["gated"]), ("false", "true"))
        self.assertIn("runtime-host/crates/longhouse-catalogd/src/schema.rs", schema["schema"])
        with mock.patch.object(rp, "ci_green", lambda sha: False):
            self.assertEqual(rp.plan(self.shas["web"], False, False)["deploy"], "false")
            self.assertEqual(rp.plan(self.shas["docs"], True, True)["deploy"], "false")

    def test_a_schema_range_waits_for_green_ci_then_takes_the_gated_lane(self):
        self.served = self.shas["terminal"]
        states = iter(["pending", "success"])
        with mock.patch.object(rp, "ci_state", lambda sha: next(states)), mock.patch.object(rp.time, "sleep"):
            result = rp.plan(self.shas["schema"], True, False, wait_ci=600)
        self.assertEqual((result["deploy"], result["gated"]), ("true", "true"))

    def test_a_generation_marker_gates_but_an_ordinary_store_change_does_not(self):
        self.served = self.shas["schema"]
        with mock.patch.object(rp, "ci_state", lambda sha: "success"):
            plain = rp.plan(self.shas["plain-store"], True, False)
            self.served = self.shas["plain-store"]
            marker = rp.plan(self.shas["generation"], True, False)
        self.assertEqual(plain["gated"], "false")
        self.assertEqual(marker["gated"], "true")
        self.assertIn("*_GENERATION marker", marker["schema"])

    def test_canary_only_needs_no_dogfood(self):
        self.served = None
        result = rp.plan(self.shas["web"], False, False)
        self.assertEqual((result["deploy"], result["sensitive"]), ("true", "false"))

    def test_an_unreadable_dogfood_is_an_error_not_a_guess(self):
        self.served = None
        with self.assertRaises(RuntimeError):
            rp.plan(self.shas["web"], True, False)

    def test_already_served_and_docs_only_do_nothing(self):
        self.served = self.shas["web"]
        self.assertEqual(rp.plan(self.shas["web"], True, False)["deploy"], "false")
        self.served = self.shas["base"]
        self.assertEqual(rp.plan(self.shas["docs"], True, False)["deploy"], "false")

    def test_never_backwards_unless_rollback(self):
        self.served = self.shas["web"]
        self.assertEqual(rp.plan(self.shas["docs"], True, False)["deploy"], "false")
        back = rp.plan(self.shas["docs"], True, True)
        self.assertEqual((back["deploy"], back["sensitive"], back["gated"]), ("true", "true", "true"))
        same = rp.plan(self.shas["web"], True, True)  # a redeploy of the served commit is explicit too
        self.assertEqual((same["deploy"], same["sensitive"], same["gated"]), ("true", "true", "true"))

    def test_a_runtime_change_in_a_non_sensitive_range_is_not_qa_gated(self):
        self.served = self.shas["docs"]
        result = rp.plan(self.shas["web"], True, False)
        self.assertEqual((result["deploy"], result["sensitive"], result["tt_commit"]), ("true", "false", ""))

    def test_a_sensitive_path_runs_qa_beside_a_fast_deploy(self):
        result = rp.plan(self.shas["auth"], True, False)
        self.assertEqual((result["deploy"], result["sensitive"], result["gated"]), ("true", "true", "false"))

    def plan_engine(self, served, sha):
        self.served = self.shas[served]
        return rp.plan(self.shas[sha], True, False)

    def test_engine_files_outside_the_normalizer_restart_nothing(self):
        for served, sha in (("engine-base", "engine-tests"), ("engine-tests", "engine-agent"), ("engine-base", "engine-agent")):
            result = self.plan_engine(served, sha)
            self.assertEqual(result["deploy"], "false", (served, sha))
            self.assertIn("no runtime input changed", result["reason"])

    def test_engine_files_the_normalizer_compiles_restart(self):
        self.assertEqual(self.plan_engine("engine-agent", "engine-src")["deploy"], "true")
        self.assertEqual(self.plan_engine("engine-src", "engine-manifest")["deploy"], "true")
        # An agent-only commit in the same range as a normalizer one: the normalizer one decides.
        self.assertEqual(self.plan_engine("engine-tests", "engine-src")["deploy"], "true")

    def test_changing_the_normalizers_module_list_restarts(self):
        (self.repo / "engine/src/normalizer.rs").write_text("mod storage_v2_shipper;\nmod daemon;\nfn main() {}\n")
        self.git("add", "-A")
        self.git("commit", "-q", "-m", "widen")
        widen = self.git("rev-parse", "HEAD")
        self.served = self.shas["engine-manifest"]
        self.assertEqual(rp.plan(widen, True, False)["deploy"], "true")

    def test_when_the_normalizers_inputs_cannot_be_read_an_engine_change_restarts(self):
        # served predates engine/src/normalizer.rs: unsure, so restart.
        self.assertEqual(self.plan_engine("generation", "engine-agent")["deploy"], "true")

    def test_only_shipped_inputs_explain_a_deploy(self):
        skipped = [
            "server/tests/a.py", "server/tests_lite/t.py", "server/zerg/qa/check.py", "server/apscheduler/a.py",
            "web/src/a.test.ts", "web/src/a.test.tsx", "web/vite.transcript.config.ts", "web/scripts/build-ios-transcript.mjs",
            "ios/Resources/Transcript/transcript.html", "schemas/host_link.yml", "config/provider-brands.json",
            "video/package.json", "runtime-host/README.md", "desktop/App.swift",
        ]
        shipped = [
            "web/src/a.ts", "web/public/a.test.ts", "web/scripts/prerender.mjs", "web/vite.config.ts",
            "video/src/demo/index.ts", "config/models.json", "server/zerg/auth.py", "schemas/transcript_shapes/a.json",
            "runtime-host/crates/longhouse-runtime/src/main.rs", "runtime-host/Cargo.lock",
        ]
        self.served = self.shas["engine-tests"]
        with mock.patch.object(rp.paths, "changed_paths", return_value=skipped + ["engine/src/daemon/mod.rs"]):
            plan = rp.plan(self.shas["engine-agent"], True, False)
            self.assertEqual((plan["deploy"], plan["runtime_inputs"], plan["no_runtime_change"]), ("false", [], "true"))
        with mock.patch.object(rp.paths, "changed_paths", return_value=skipped + shipped):
            self.assertEqual(rp.runtime_inputs(self.served, self.shas["engine-agent"]), shipped)

    def test_a_web_only_range_still_deploys(self):
        self.served = self.shas["docs"]
        self.assertEqual(rp.plan(self.shas["web"], True, False)["deploy"], "true")

    def test_a_burst_of_pushes_becomes_one_release(self):
        self.served = self.shas["docs"]
        # The older push's release sees the newer push's release and stands down; the newest finds none and deploys.
        with mock.patch.object(rp, "newer_release_commit", lambda sha: self.shas["auth"]), mock.patch.object(rp.time, "sleep"):
            old = rp.plan(self.shas["web"], True, False, settle=300)
        self.assertEqual(old["deploy"], "false")
        self.assertIn("superseded", old["reason"])
        clock = iter([0, 100, 200, 300])
        with mock.patch.object(rp, "newer_release_commit", lambda sha: None), mock.patch.object(rp.time, "sleep") as sleep, \
             mock.patch.object(rp.time, "monotonic", lambda: next(clock)):
            newest = rp.plan(self.shas["auth"], True, False, settle=300)
        self.assertEqual(newest["deploy"], "true")
        self.assertTrue(sleep.called)

    def test_nothing_to_settle_for_and_nothing_settled_by_hand(self):
        self.served = self.shas["base"]
        with mock.patch.object(rp, "newer_release_commit", lambda sha: self.fail("no deploy, no settle")):
            self.assertEqual(rp.plan(self.shas["docs"], True, False, settle=300)["deploy"], "false")
        # A rollback is explicit and never waits.
        with mock.patch.object(rp, "newer_release_commit", lambda sha: self.fail("a rollback never settles")):
            self.assertEqual(rp.plan(self.shas["web"], True, True, settle=300)["deploy"], "true")

    def test_a_failed_lookup_releases_rather_than_stalls(self):
        self.served = self.shas["docs"]
        def boom(sha):
            raise RuntimeError("gh down")
        with mock.patch.object(rp, "newer_release_commit", boom):
            self.assertEqual(rp.plan(self.shas["web"], True, False, settle=300)["deploy"], "true")

    def test_a_bot_commit_without_a_release_run_does_not_supersede(self):
        self.git("update-ref", "refs/remotes/origin/main", self.shas["engine-src"])
        with mock.patch.object(rp.subprocess, "run", wraps=subprocess.run), \
             mock.patch.object(rp, "gh_json", lambda *a: {"workflow_runs": []}):
            self.assertIsNone(rp.newer_release_commit(self.shas["generation"]))
        with mock.patch.object(rp, "gh_json", lambda *a: {"workflow_runs": [{"conclusion": "cancelled"}]}):
            self.assertIsNone(rp.newer_release_commit(self.shas["generation"]))
        with mock.patch.object(rp, "gh_json", lambda *a: {"workflow_runs": [{"conclusion": None}]}):
            self.assertEqual(rp.newer_release_commit(self.shas["generation"]), self.git("rev-parse", self.shas["engine-base"] + "~1"))

    def test_runtime_image_globs_come_from_the_path_filters(self):
        globs = rp.runtime_image_globs()
        self.assertIn("server/**", globs)
        self.assertIn("scripts/ops/oci_registry.py", globs)
        # The Runtime Host's shape canary compiles the catalogs in; the census script does not ship.
        self.assertIn("schemas/transcript_shapes/**", globs)
        self.assertNotIn("scripts/qa/transcript_census.py", globs)
        self.assertNotIn("docs/**", globs)


class SchemaWindowTests(RepoFixture):
    """The quiet window: a schema range is held outside it, everything else is not."""

    def setUp(self):
        super().setUp()
        self.served = self.shas["terminal"]

    def plan_outside_window(self, sha, **kwargs):
        with mock.patch.object(rp, "window_open", lambda *a, **k: False), \
             mock.patch.object(rp, "ci_state", lambda s: "success"):
            return rp.plan(self.shas[sha], True, False, wait_ci=600, **kwargs)

    def test_a_schema_range_outside_the_window_is_held_and_says_why(self):
        result = self.plan_outside_window("schema")
        self.assertEqual((result["deploy"], result["gated"], result["hold"]), ("true", "true", "true"))
        self.assertIn("quiet window", result["reason"])
        self.assertIn("schema_now=true", result["reason"])
        self.assertEqual(result["window"], rp.SCHEMA_WINDOW_DEFAULT)

    def test_the_explicit_flag_and_the_open_window_deploy_it(self):
        today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
        self.assertEqual(self.plan_outside_window("schema", schema_now=True, schema_now_confirm=today)["hold"], "false")
        with mock.patch.object(rp, "ci_state", lambda s: "success"):  # setUp's window_open says open
            self.assertEqual(rp.plan(self.shas["schema"], True, False, wait_ci=600)["hold"], "false")

    def test_schema_now_without_todays_utc_date_fails_plan_with_a_clear_message(self):
        today = datetime.now(timezone.utc).strftime("%Y-%m-%d")
        for confirm in ("", "2020-01-01", "yes", today[:-1]):
            with self.assertRaises(ValueError) as caught:
                self.plan_outside_window("schema", schema_now=True, schema_now_confirm=confirm)
            self.assertIn(f"schema_now_confirm set to today's UTC date ({today})", str(caught.exception))
            self.assertIn("only on David's request", str(caught.exception))
        # Without schema_now the confirmation is irrelevant, and a stray one is harmless.
        self.assertEqual(self.plan_outside_window("schema", schema_now_confirm="junk")["hold"], "true")
        self.assertEqual(rp.main(["plan", "--sha", self.shas["schema"], "--dogfood", "--schema-now"]), 1)

    def test_a_fast_range_and_a_rollback_never_wait_for_the_window(self):
        self.served = self.shas["docs"]
        with mock.patch.object(rp, "window_open", lambda *a, **k: self.fail("a fast range ignores the window")):
            fast = rp.plan(self.shas["web"], True, False)
            rollback = rp.plan(self.shas["docs"], True, True)
        self.assertEqual((fast["gated"], fast["hold"]), ("false", "false"))
        self.assertEqual((rollback["gated"], rollback["hold"]), ("true", "false"))

    def test_a_held_range_with_red_ci_is_still_not_deployed(self):
        with mock.patch.object(rp, "window_open", lambda *a, **k: False), mock.patch.object(rp, "ci_state", lambda s: "failure"):
            result = rp.plan(self.shas["schema"], True, False, wait_ci=600)
        self.assertEqual((result["deploy"], result["hold"]), ("false", "false"))


class WindowMathTests(unittest.TestCase):
    CHICAGO = "02:00-06:00 America/Chicago"

    def at(self, text):  # a UTC wall time in December (Chicago is UTC-6)
        return datetime.fromisoformat(text).replace(tzinfo=timezone.utc)

    def test_the_default_window_is_two_to_six_in_chicago(self):
        self.assertTrue(rp.window_open(self.CHICAGO, self.at("2026-12-06T08:00")))   # 02:00 CST
        self.assertTrue(rp.window_open(self.CHICAGO, self.at("2026-12-06T11:59")))   # 05:59 CST
        self.assertFalse(rp.window_open(self.CHICAGO, self.at("2026-12-06T12:00")))  # 06:00 CST
        self.assertFalse(rp.window_open(self.CHICAGO, self.at("2026-12-06T20:04")))  # the 2026-12-06 incident, 14:04 CST
        self.assertFalse(rp.window_open(self.CHICAGO, self.at("2026-12-06T07:59")))

    def test_summer_time_moves_the_window_in_utc(self):
        self.assertTrue(rp.window_open(self.CHICAGO, self.at("2026-07-06T07:00")))   # 02:00 CDT
        self.assertFalse(rp.window_open(self.CHICAGO, self.at("2026-07-06T11:00")))  # 06:00 CDT

    def test_margin_requires_time_left_in_the_window(self):
        self.assertTrue(rp.window_open(self.CHICAGO, self.at("2026-12-06T10:59"), margin_minutes=60))
        self.assertFalse(rp.window_open(self.CHICAGO, self.at("2026-12-06T11:01"), margin_minutes=60))

    def test_a_window_may_wrap_midnight_and_always_turns_the_rule_off(self):
        self.assertTrue(rp.window_open("22:00-04:00 America/Chicago", self.at("2026-12-07T05:00")))  # 23:00 CST
        self.assertFalse(rp.window_open("22:00-04:00 America/Chicago", self.at("2026-12-06T20:00")))
        self.assertTrue(rp.window_open("always", self.at("2026-12-06T20:04")))
        with self.assertRaises(ValueError):
            rp.window_open("nonsense", self.at("2026-12-06T20:04"))


class WindowDispatchTests(RepoFixture):
    def setUp(self):
        super().setUp()
        self.runs: list = []
        self.dispatched: list = []
        patches = [
            mock.patch.object(rp, "gh_json", lambda *a: {"workflow_runs": self.runs}),
            mock.patch.object(rp.subprocess, "run", self.fake_run),
            mock.patch.object(rp, "main_head", lambda: self.shas["schema"]),
        ]
        for p in patches:
            p.start()
            self.addCleanup(p.stop)
        self.served = self.shas["terminal"]

    real_run = staticmethod(subprocess.run)

    def fake_run(self, cmd, **kwargs):
        if cmd[:3] == ["gh", "workflow", "run"]:
            self.dispatched.append(cmd)
            return subprocess.CompletedProcess(cmd, 0, "", "")
        if "fetch" in cmd:  # no remote in the temporary repo
            return subprocess.CompletedProcess(cmd, 0, "", "")
        return self.real_run(cmd, **kwargs)

    def test_it_dispatches_the_waiting_schema_release_inside_the_window(self):
        out = rp.window_dispatch()
        self.assertEqual(out["dispatched"], "true")
        self.assertIn(f"sha={self.shas['schema']}", self.dispatched[0])
        self.assertIn("dogfood=true", self.dispatched[0])

    def test_it_does_nothing_outside_the_window_when_nothing_waits_or_one_is_running(self):
        with mock.patch.object(rp, "window_open", lambda *a, **k: False):
            self.assertEqual(rp.window_dispatch()["dispatched"], "false")
        self.served = self.shas["schema"]
        self.assertEqual(rp.window_dispatch()["dispatched"], "false")
        self.served = self.shas["terminal"]
        self.runs.append({"head_sha": self.shas["schema"]})
        self.assertEqual(rp.window_dispatch()["dispatched"], "false")
        self.assertEqual(self.dispatched, [])


class TerminalTruthTests(unittest.TestCase):
    def state(self, rows, covered=None):
        with mock.patch.object(rp, "gh_json", lambda *a: rows if "statuses" in a[1] else {"workflow_runs": []}), \
             mock.patch.object(rp.cover, "covering", lambda *a, **k: covered):
            return rp.terminal_truth_state("a" * 40)

    def test_a_github_actions_success_passes(self):
        self.assertEqual(self.state([OK])[0], 0)

    def test_failed_errored_or_foreign_statuses_refuse_even_when_covered(self):
        for row in ({**OK, "state": "failure"}, {**OK, "state": "error"}, {**OK, "creator": {"login": "someone"}}):
            self.assertEqual(self.state([row], covered=("b" * 40, "u"))[0], rp.REFUSED)

    def test_missing_or_pending_waits_unless_a_later_commit_covers_it(self):
        self.assertEqual(self.state([])[0], rp.WAITING)
        self.assertEqual(self.state([{**OK, "state": "pending"}])[0], rp.WAITING)
        self.assertEqual(self.state([], covered=("b" * 40, "u"))[0], 0)

    def test_wait_gives_up_at_the_deadline(self):
        with mock.patch.object(rp, "terminal_truth_state", lambda c: (rp.WAITING, "pending")), mock.patch.object(rp.time, "sleep"):
            self.assertEqual(rp.wait_terminal_truth("a" * 40, 0), rp.WAITING)



class GhRetryTests(unittest.TestCase):
    def test_a_dropped_connection_is_retried_and_a_real_error_is_not(self):
        def proc(code, out="", err=""):
            return subprocess.CompletedProcess([], code, out, err)

        answers = iter([proc(1, err="error connecting to api.github.com"), proc(1, err="HTTP 502: Bad Gateway"), proc(0, out='{"ok": 1}')])
        slept = []
        with mock.patch.object(rp.subprocess, "run", lambda *a, **k: next(answers)), \
             mock.patch.object(rp.time, "sleep", slept.append), mock.patch.object(rp, "log", lambda _m: None):
            self.assertEqual(rp.gh_json("api", "x"), {"ok": 1})
        self.assertEqual(slept, list(rp.GH_RETRY_DELAYS[:2]))

        slept.clear()
        with mock.patch.object(rp.subprocess, "run", lambda *a, **k: proc(1, err="HTTP 404: Not Found")), \
             mock.patch.object(rp.time, "sleep", slept.append):
            with self.assertRaises(RuntimeError):
                rp.gh_json("api", "x")
        self.assertEqual(slept, [])

        with mock.patch.object(rp.subprocess, "run", lambda *a, **k: proc(1, err="error connecting to api.github.com")), \
             mock.patch.object(rp.time, "sleep", slept.append), mock.patch.object(rp, "log", lambda _m: None):
            with self.assertRaises(RuntimeError):
                rp.gh_json("api", "x")
        self.assertEqual(slept, list(rp.GH_RETRY_DELAYS))

if __name__ == "__main__":
    unittest.main()
