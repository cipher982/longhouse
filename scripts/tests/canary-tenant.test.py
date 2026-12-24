#!/usr/bin/env python3
"""scripts/ops/canary_tenant.py: which tenants it may touch, how the canary is found, and minting."""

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
                ct.instances()
            self.assertIn("production", str(caught.exception))
        with mock.patch.dict(os.environ, {"CONTROL_PLANE_URL": "", "CONTROL_PLANE_ADMIN_TOKEN": ""}):
            with self.assertRaises(ct.control_plane_api.ControlPlaneError):
                ct.instances()

    def test_the_canary_is_the_newest_active_release_canary_tenant(self) -> None:
        self.assertEqual(ct.pick_canary(ROWS), "release-canary-260101000000")
        only_old = [row for row in ROWS if row["id"] != 3]
        self.assertEqual(ct.pick_canary(only_old), "release-canary-a")
        with self.assertRaises(ct.ToolError):
            ct.pick_canary([row for row in ROWS if row["id"] in (1, 4, 5)])

    def test_new_names_match_what_the_host_agent_allows(self) -> None:
        self.assertRegex(ct.new_name("release-canary"), r"^release-canary-\d{12}$")
        self.assertRegex(ct.new_name("rh"), r"^rh-\d{12}[0-9a-f]{4}$")
        for prefix in ("release-canary", "rh"):
            ct.refuse_unless_test_tenant(ct.new_name(prefix))

    def test_a_tenant_that_never_serves_is_deprovisioned_by_create_and_its_name_is_exported(self) -> None:
        calls: list = []
        with tempfile.TemporaryDirectory() as tmp:
            env_file = Path(tmp) / "env"
            responses = iter([(200, {}), ])
            with mock.patch.dict(os.environ, {"GITHUB_ENV": str(env_file)}), \
                 mock.patch.object(ct, "api", lambda m, p, b=None, **k: (calls.append((m, p)) or next(responses))), \
                 mock.patch.object(ct, "row_for", lambda name: {"status": "failed", "provisioning_error": "x"}), \
                 mock.patch.object(ct, "deprovision", lambda name, **kw: calls.append(("deprovision", name))):
                with self.assertRaises(ct.ToolError):
                    ct.create("rh")
            exported = env_file.read_text(encoding="utf-8").strip()
        self.assertRegex(exported, r"^CREATED_TENANT=rh-")
        self.assertEqual(calls[-1][0], "deprovision")


class MintTests(unittest.TestCase):
    def test_mint_posts_to_the_ci_route_and_returns_id_and_token(self) -> None:
        calls = []

        def fake_api(method, path, body=None, **_):
            calls.append((method, path, body))
            return 200, {"id": "tok-1", "token": "zdt_abc", "device_id": body["device_id"]}

        with mock.patch.object(ct, "api", fake_api):
            self.assertEqual(ct.mint("release-canary-a", "ci-1"), ("tok-1", "zdt_abc"))
        self.assertEqual(calls, [("POST", "/api/ci/device-tokens", {"subdomain": "release-canary-a", "device_id": "ci-1"})])

    def test_mint_for_a_forbidden_tenant_does_not_call_the_control_plane(self) -> None:
        with mock.patch.object(ct, "api", side_effect=AssertionError("must not call")):
            with self.assertRaises(ct.ToolError):
                ct.mint("david010", "ci-1")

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

        def fake_api(method, path, body=None, **_):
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

    def test_a_refused_browser_session_fails(self) -> None:
        with mock.patch.object(ct, "api", lambda *a, **k: (404, {"detail": "not enabled"})):
            with self.assertRaises(ct.ToolError):
                ct.mint_browser_session("release-canary-a")


if __name__ == "__main__":
    unittest.main()
