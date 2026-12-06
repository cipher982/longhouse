#!/usr/bin/env python3
"""release_health.py against a local fake tenant and control plane."""

from __future__ import annotations

import importlib.util
import json
import os
import sys
import threading
import unittest
from http.server import BaseHTTPRequestHandler, HTTPServer
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("release_health", ROOT / "scripts" / "ops" / "release_health.py")
rh = importlib.util.module_from_spec(spec)
sys.modules["release_health"] = rh
spec.loader.exec_module(rh)


def serve(script):
    """A server that answers each request from `script`, a list of (code, body); the last repeats."""
    seen = []

    class Handler(BaseHTTPRequestHandler):
        def respond(self):
            length = int(self.headers.get("Content-Length") or 0)
            seen.append((self.command, self.path, self.rfile.read(length), dict(self.headers)))
            code, body = script[min(len(seen) - 1, len(script) - 1)]
            payload = json.dumps(body).encode()
            self.send_response(code)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(payload)))
            self.end_headers()
            self.wfile.write(payload)

        do_GET = do_POST = respond

        def log_message(self, *args):
            pass

    server = HTTPServer(("127.0.0.1", 0), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()
    return server, f"http://127.0.0.1:{server.server_port}", seen


class ServedTests(unittest.TestCase):
    def run_served(self, script, budget=3, interval=0.05):
        server, url, seen = serve(script)
        self.addCleanup(server.shutdown)
        return rh.served(url, budget, interval), seen

    def test_a_503_window_then_a_pass_is_healthy_and_reports_the_wait(self):
        code, seen = self.run_served([(503, {"status": "fail"}), (503, {"status": "fail"}), (200, {"status": "pass", "elapsed_ms": 9})])
        self.assertEqual(code, 0)
        self.assertEqual(len(seen), 3)

    def test_never_healthy_within_the_budget_fails(self):
        code, seen = self.run_served([(503, {"status": "fail", "error": "CatalogUnavailable"})], budget=0.3)
        self.assertEqual(code, 1)
        self.assertGreater(len(seen), 1)

    def test_a_build_without_the_route_is_not_a_failure(self):
        self.assertEqual(self.run_served([(404, {})])[0], 0)

    def test_an_unreachable_tenant_fails_after_the_budget(self):
        with mock.patch.object(rh.time, "sleep"):
            self.assertEqual(rh.served("http://127.0.0.1:9", 0.0, 1), 1)


class AlertTests(unittest.TestCase):
    def post(self, script, env):
        server, url, seen = serve(script)
        self.addCleanup(server.shutdown)
        with mock.patch.dict(os.environ, {**env, "CONTROL_PLANE_URL": url}, clear=False):
            code = rh.main(["alert", "--subdomain", "david010", "--check", "release_health", "--title", "t", "--body", "b"])
        return code, seen

    def test_posts_the_alert_with_the_admin_token(self):
        code, seen = self.post([(200, {"id": 1})], {"CONTROL_PLANE_ADMIN_TOKEN": "tok"})
        self.assertEqual(code, 0)
        method, path, body, headers = seen[0]
        self.assertEqual((method, path), ("POST", "/api/instances/ops-alerts"))
        self.assertEqual(json.loads(body)["subdomain"], "david010")
        self.assertEqual(headers["X-Admin-Token"], "tok")

    def test_a_control_plane_without_the_route_never_fails_the_caller(self):
        self.assertEqual(self.post([(404, {})], {"CONTROL_PLANE_ADMIN_TOKEN": "tok"})[0], 0)

    def test_missing_credentials_are_reported_not_fatal(self):
        with mock.patch.dict(os.environ, {"CONTROL_PLANE_URL": "", "CONTROL_PLANE_ADMIN_TOKEN": ""}):
            self.assertEqual(rh.main(["alert", "--subdomain", "x", "--check", "c", "--title", "t"]), 0)


if __name__ == "__main__":
    unittest.main()
