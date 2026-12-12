#!/usr/bin/env python3
"""scripts/ops/canary_tenant.py: which tenants it may touch, how the canary is found, and the self-heal decision."""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
spec = importlib.util.spec_from_file_location("canary_tenant", ROOT / "scripts" / "ops" / "canary_tenant.py")
ct = importlib.util.module_from_spec(spec)
sys.modules["canary_tenant"] = ct
spec.loader.exec_module(ct)

ROWS = [
    {"id": 1, "subdomain": "kernel-canary", "status": "deprovisioned"},
    {"id": 2, "subdomain": "release-canary-a", "status": "active"},
    {"id": 3, "subdomain": "release-canary-260101000000", "status": "active"},
    {"id": 4, "subdomain": "release-canary-b", "status": "deprovisioned"},
    {"id": 5, "subdomain": "hosted-qa-a", "status": "active"},
]


class GuardTests(unittest.TestCase):
    def test_only_canary_and_rh_tenants_are_touchable_and_never_dogfood(self) -> None:
        for good in ("release-canary-a", "release-canary-260101000000", "rh-12060102ab12", "RH-ABC"):
            self.assertEqual(ct.refuse_unless_test_tenant(good), good.lower())
        for bad in ("david010", "demo", "", "hosted-qa-a", "kernel-canary", "release-canary", "xrh-1", "rh-", "../rh-a"):
            with self.assertRaises(ct.ToolError, msg=bad):
                ct.refuse_unless_test_tenant(bad)

    def test_it_refuses_the_production_control_plane_and_a_missing_one(self) -> None:
        with mock.patch.dict(os.environ, {"CONTROL_PLANE_URL": "https://control.longhouse.ai/", "CONTROL_PLANE_ADMIN_TOKEN": "x"}):
            with self.assertRaises(ct.ToolError) as caught:
                ct.control_plane()
            self.assertIn("production", str(caught.exception))
        with mock.patch.dict(os.environ, {"CONTROL_PLANE_URL": "", "CONTROL_PLANE_ADMIN_TOKEN": ""}):
            with self.assertRaises(ct.ToolError):
                ct.control_plane()

    def test_the_canary_is_the_newest_active_release_canary_tenant(self) -> None:
        self.assertEqual(ct.pick_canary(ROWS), "release-canary-260101000000")
        only_old = [row for row in ROWS if row["id"] != 3]
        self.assertEqual(ct.pick_canary(only_old), "release-canary-a")
        with self.assertRaises(ct.ToolError):
            ct.pick_canary([row for row in ROWS if row["id"] in (1, 4, 5)])
        # The default is a fallback for a name that is not release-canary-*, never an override of a newer canary.
        self.assertEqual(ct.pick_canary(ROWS, default="hosted-qa-a"), "release-canary-260101000000")

    def test_new_names_match_what_the_host_agent_allows(self) -> None:
        self.assertRegex(ct.new_name("release-canary"), r"^release-canary-\d{12}$")
        self.assertRegex(ct.new_name("rh"), r"^rh-\d{12}[0-9a-f]{4}$")
        for prefix in ("release-canary", "rh"):
            ct.refuse_unless_test_tenant(ct.new_name(prefix))


class ClassificationTests(unittest.TestCase):
    def test_infrastructure_failures_are_told_from_the_images(self) -> None:
        for text in (
            "failure The read operation timed out prepare",
            "Deployment d-1 ended paused.",
            "Deployment targets are not eligible: release-canary-a: tenant is paused",
            "host agent unreachable",
            "Timed out waiting for deployment d-2.",
            "Failed to submit deployment (HTTP 502)",
        ):
            self.assertTrue(ct.is_infrastructure_failure(text), text)
        for text in (
            "Deployment d-1 ended rolled_back. readiness check failed",
            "migration failed: timed out waiting for lock",  # an image problem wins over a timeout word
            "ownership transferred: superseded by an explicit rollback",
            "Smoke test failed",
            "",
        ):
            self.assertFalse(ct.is_infrastructure_failure(text), text)

    def test_the_deployment_id_is_read_from_the_deploy_log(self) -> None:
        log = "Submitted durable deployment d-20261206-174535-7691d1 for instance 13.\nDeployment d-20261206-174535-7691d1 ended failure."
        self.assertEqual(ct.deployment_id_from(log), "d-20261206-174535-7691d1")
        self.assertEqual(ct.deployment_id_from("nothing submitted"), "")


class HealTests(unittest.TestCase):
    def run_heal(self, detail: dict, log_text: str, subdomain: str = "release-canary-a"):
        events: list[str] = []
        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "deploy.log"
            log.write_text(log_text, encoding="utf-8")
            summary_file = Path(tmp) / "summary.md"
            fake_alert = mock.Mock(side_effect=lambda args: events.append(f"alert {args.check}") or 0)
            with mock.patch.dict(os.environ, {"GITHUB_STEP_SUMMARY": str(summary_file)}), \
                 mock.patch.object(ct, "api", lambda method, path, body=None, timeout=60: (200, detail)), \
                 mock.patch.object(ct, "deprovision", lambda name, wait=0.0, sleep=5.0: events.append(f"deprovision {name}")), \
                 mock.patch.object(ct, "create", lambda prefix, **kw: events.append(f"create {prefix}") or "release-canary-new"), \
                 mock.patch.dict(sys.modules, {"release_health": mock.Mock(alert=fake_alert)}):
                try:
                    result = ct.heal(subdomain, str(log), "https://run")
                    error = None
                except ct.ToolError as exc:
                    result, error = None, exc
            return result, error, events, summary_file.read_text(encoding="utf-8") if summary_file.exists() else ""

    INFRA = {"status": "failure", "failed_instances": [{"subdomain": "release-canary-a"}],
             "target_evidence": [{"disposition": "failure", "error": "The read operation timed out", "phase": "prepare"}]}

    def test_an_infrastructure_failure_records_evidence_alerts_creates_the_replacement_then_retires_the_old_one_once(self) -> None:
        result, error, events, summary = self.run_heal(self.INFRA, "Submitted durable deployment d-9 for instance 2.\nTimed out")
        self.assertEqual((result, error), ("release-canary-new", None))
        self.assertEqual(events, ["alert release_canary_heal", "create release-canary", "deprovision release-canary-a"])
        self.assertIn("d-9", summary)
        self.assertIn("The read operation timed out", summary)
        self.assertIn("then deprovisioning release-canary-a", summary)

    def test_an_image_failure_alerts_and_fails_without_touching_the_tenant(self) -> None:
        detail = {"status": "rolled_back", "target_evidence": [{"disposition": "rolled_back", "error": "readiness check failed"}]}
        result, error, events, summary = self.run_heal(detail, "Submitted durable deployment d-9 for instance 2.")
        self.assertIsNone(result)
        self.assertIsNotNone(error)
        self.assertEqual(events, ["alert release_canary_heal"])
        self.assertIn("not replacing the tenant", summary)

    def test_a_failed_replacement_leaves_the_old_canary_alone(self) -> None:
        events: list[str] = []

        def failing_create(prefix, **kw):
            events.append("create")
            raise ct.ToolError("never became ready")

        with tempfile.TemporaryDirectory() as tmp:
            log = Path(tmp) / "deploy.log"
            log.write_text("Submitted durable deployment d-9 for instance 2.", encoding="utf-8")
            with mock.patch.object(ct, "api", lambda *a, **k: (200, self.INFRA)), \
                 mock.patch.object(ct, "deprovision", lambda name, **kw: events.append(f"deprovision {name}")), \
                 mock.patch.object(ct, "create", failing_create), \
                 mock.patch.dict(sys.modules, {"release_health": mock.Mock(alert=lambda args: 0)}):
                with self.assertRaises(ct.ToolError):
                    ct.heal("release-canary-a", str(log))
        self.assertEqual(events, ["create"])

    def test_a_tenant_that_never_serves_is_deprovisioned_by_create_and_its_name_is_exported(self) -> None:
        calls: list = []
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            responses = iter([(200, {}), ])
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file)}), \
                 mock.patch.object(ct, "api", lambda m, p, b=None, timeout=60: (calls.append((m, p)) or next(responses))), \
                 mock.patch.object(ct, "row_for", lambda name: {"status": "failed", "provisioning_error": "x"}), \
                 mock.patch.object(ct, "deprovision", lambda name, **kw: calls.append(("deprovision", name))):
                with self.assertRaises(ct.ToolError):
                    ct.create("rh")
            exported = env_file.read_text(encoding="utf-8").strip()
        self.assertRegex(exported, r"^CREATED_TENANT=rh-")
        self.assertEqual(calls[-1][0], "deprovision")

    def test_it_only_ever_replaces_a_canary_tenant(self) -> None:
        for name in ("david010", "rh-abc", "hosted-qa-a"):
            result, error, events, _ = self.run_heal(self.INFRA, "", subdomain=name)
            self.assertIsNone(result, name)
            self.assertIsInstance(error, ct.ToolError, name)
            self.assertEqual(events, [], name)


class MintTests(unittest.TestCase):
    def test_mint_posts_to_the_ci_route_and_returns_id_and_token(self) -> None:
        calls = []

        def fake_api(method, path, body=None, timeout=60):
            calls.append((method, path, body))
            return 200, {"id": "tok-1", "token": "zdt_abc", "device_id": body["device_id"]}

        with mock.patch.object(ct, "api", fake_api):
            self.assertEqual(ct.mint("release-canary-a", "ci-1"), ("tok-1", "zdt_abc"))
        self.assertEqual(calls, [("POST", "/api/ci/device-tokens", {"subdomain": "release-canary-a", "device_id": "ci-1"})])

    def test_mint_for_a_forbidden_tenant_does_not_call_the_control_plane(self) -> None:
        with mock.patch.object(ct, "api", side_effect=AssertionError("must not call")):
            with self.assertRaises(ct.ToolError):
                ct.mint("david010", "ci-1")

    def test_a_disabled_route_fails_at_once_instead_of_retrying(self) -> None:
        slept = []
        with mock.patch.object(ct, "api", lambda *a, **k: (404, {"detail": "not enabled"})), mock.patch.object(ct.time, "sleep", slept.append):
            with self.assertRaises(ct.ToolError):
                ct.mint("release-canary-a", "ci-1")
        self.assertEqual(slept, [])

    def test_a_restarting_control_plane_is_waited_out_and_an_application_error_is_not(self) -> None:
        answers = iter([(0, {}), (502, {"detail": "error code: 502"}), (503, {}), (200, {"id": "tok-1", "token": "zdt_x"})])
        slept = []
        with mock.patch.object(ct, "api", lambda *a, **k: next(answers)), mock.patch.object(ct.time, "sleep", slept.append):
            self.assertEqual(ct.mint("release-canary-a", "ci-1"), ("tok-1", "zdt_x"))
        self.assertEqual(len(slept), 3)

        slept.clear()
        with mock.patch.object(ct, "api", lambda *a, **k: (502, {})), mock.patch.object(ct.time, "sleep", slept.append):
            with self.assertRaises(ct.ToolError):
                ct.mint("release-canary-a", "ci-1")
        self.assertGreaterEqual(sum(slept), ct.READ_RETRY_SECONDS)

        slept.clear()
        with mock.patch.object(ct, "api", lambda *a, **k: (500, {"detail": "bug"})), mock.patch.object(ct.time, "sleep", slept.append):
            with self.assertRaises(ct.ToolError):
                ct.mint("release-canary-a", "ci-1")
        self.assertEqual(len(slept), 2)


    def test_one_mint_can_be_exported_under_a_second_name(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file), "CONTROL_PLANE_URL": "https://canary.example", "CONTROL_PLANE_ADMIN_TOKEN": "x"}), \
                 mock.patch.object(ct, "mint", lambda sub, dev: ("tok-1", "zdt_secret")), mock.patch("sys.stdout"):
                ct.main(["mint", "--subdomain", "release-canary-a", "--device-id", "d", "--github-env", "A", "--also", "B"])
            lines = env_file.read_text(encoding="utf-8").splitlines()
        self.assertIn("A=zdt_secret", lines)
        self.assertIn("B=zdt_secret", lines)

    def test_github_env_export_masks_the_token_and_never_prints_it_as_a_value(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file), "CONTROL_PLANE_URL": "https://canary.example", "CONTROL_PLANE_ADMIN_TOKEN": "x"}), \
                 mock.patch.object(ct, "mint", lambda sub, dev: ("tok-1", "zdt_secret")):
                with mock.patch("sys.stdout") as out:
                    code = ct.main(["mint", "--subdomain", "release-canary-a", "--device-id", "d", "--github-env", "SMOKE_RUNTIME_TOKEN"])
            self.assertEqual(code, 0)
            written = "".join(call.args[0] for call in out.write.call_args_list)
            self.assertIn("::add-mask::zdt_secret", written)
            self.assertEqual(env_file.read_text(encoding="utf-8").splitlines(), ["SMOKE_RUNTIME_TOKEN=zdt_secret", "SMOKE_RUNTIME_TOKEN_ID=tok-1"])

    def test_mint_browser_session_posts_to_ci_route_and_masks_jwt(self) -> None:
        calls = []
        jwt = "eyJhbGciOiJSUzI1NiJ9.eyJzdWIiOiJjcC0xIn0.sig"

        def fake_api(method, path, body=None, timeout=60):
            calls.append((method, path, body))
            return 200, {"cookie_name": "__Host-lh_session", "token": jwt, "expires_in": 600}

        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file), "CONTROL_PLANE_URL": "https://canary.example", "CONTROL_PLANE_ADMIN_TOKEN": "x"}), \
                 mock.patch.object(ct, "api", fake_api):
                with mock.patch("sys.stdout") as out:
                    code = ct.main(["mint-browser-session", "--subdomain", "release-canary-a", "--github-env", "SMOKE_BROWSER_SESSION_TOKEN"])
            self.assertEqual(code, 0)
            written = "".join(call.args[0] for call in out.write.call_args_list)
            self.assertIn(f"::add-mask::{jwt}", written)
            self.assertEqual(env_file.read_text(encoding="utf-8").splitlines(), [f"SMOKE_BROWSER_SESSION_TOKEN={jwt}"])
        self.assertEqual(calls, [("POST", "/api/ci/browser-session", {"subdomain": "release-canary-a"})])

    def test_mint_browser_session_skips_cleanly_on_unrolled_404_and_fails_on_refusal(self) -> None:
        with mock.patch.object(ct, "api", side_effect=AssertionError("must not call")):
            with self.assertRaises(ct.ToolError):
                ct.mint_browser_session("david010")

        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file)}), \
                 mock.patch.object(ct, "api", lambda *a, **k: (404, {"detail": "Not Found"})), \
                 mock.patch("sys.stderr"):
                code = ct.main(["mint-browser-session", "--subdomain", "release-canary-a", "--github-env", "SMOKE_BROWSER_SESSION_TOKEN"])
            self.assertEqual(code, 0)
            self.assertFalse(env_file.exists())

        for status, detail in ((404, "CI device tokens are not enabled on this control plane"), (403, "refused")):
            with mock.patch.object(ct, "api", lambda *a, s=status, d=detail, **k: (s, {"detail": d})):
                with self.assertRaises(ct.ToolError):
                    ct.mint_browser_session("release-canary-a")



class ApiRetryTests(unittest.TestCase):
    def test_reads_ride_out_a_control_plane_restart_and_writes_do_not_retry(self) -> None:
        answers = iter([(502, {}), (0, {}), (200, {"instances": []})])
        calls, slept = [], []

        def once(method, path, body, timeout):
            calls.append(method)
            return next(answers)

        with mock.patch.object(ct, "_api_once", once), mock.patch.object(ct.time, "sleep", slept.append), mock.patch("sys.stderr"):
            self.assertEqual(ct.instances(), [])
        self.assertEqual((calls, len(slept)), (["GET"] * 3, 2))

        calls.clear()
        with mock.patch.object(ct, "_api_once", lambda m, p, b, t: (calls.append(m) or (502, {}))), mock.patch.object(ct.time, "sleep", slept.append):
            self.assertEqual(ct.api("POST", "/api/x", {}), (502, {}))
        self.assertEqual(calls, ["POST"])

        slept.clear()
        with mock.patch.object(ct, "_api_once", lambda m, p, b, t: (502, {})), mock.patch.object(ct.time, "sleep", slept.append), mock.patch("sys.stderr"):
            self.assertEqual(ct.api("GET", "/api/x")[0], 502)
        self.assertGreaterEqual(sum(slept), ct.READ_RETRY_SECONDS)
        self.assertLess(sum(slept), ct.READ_RETRY_SECONDS + ct.READ_RETRY_DELAY_MAX)


if __name__ == "__main__":
    unittest.main()
