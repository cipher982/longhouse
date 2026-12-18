"""Shared runtime benchmark checks with fake Linux process files and HTTP responses."""

import contextlib
import io
import json
import os
import sys
import tempfile
import unittest
from pathlib import Path
from unittest.mock import Mock
from unittest.mock import patch

sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "qa"))
import shared_host_density as bench  # noqa: E402


class DensityTests(unittest.TestCase):
    def test_warms_each_host_rejects_neighbors_and_reopens_with_original_token(self):
        args = Mock(counts=[1, 5, 10, 50], rounds=2, idle_seconds=15, settle_seconds=1)
        rejected = set()
        reopened = []

        def request(port, tenant, path, token=None, expected=200):
            host = tenant["host"]
            if path == "/api/internal/auth/sessions":
                self.assertNotIn("token", tenant)
                return {"token": host}, 5
            if expected == 401:
                self.assertNotEqual(token, host)
                rejected.add(host)
            else:
                self.assertEqual(token, host)
                if path == "/api/auth/status":
                    if rejected:
                        reopened.append(host)
                    return {"user": {"email": tenant["owner_email"]}}, 1
            return {"sessions": []}, 1

        with (
            tempfile.TemporaryDirectory() as temp,
            patch.object(bench, "listener", return_value=8000),
            patch.object(bench, "descriptors", return_value=[]),
            patch.object(bench, "request", side_effect=request),
            patch.object(bench, "measure", return_value={}),
            patch.object(bench, "emit") as emit,
        ):
            child = Mock(pid=123)
            child.poll.return_value = None
            tenants = bench.create_tenants(Path(temp), 50, 15)
            bench.run(child, Path(temp), tenants, args)
            self.assertEqual(len(rejected), 50)
            self.assertEqual(reopened, [tenants[0]["host"]])
            self.assertEqual(
                [
                    call.kwargs["timeline_ms"]["n"]
                    for call in emit.call_args_list
                    if call.args[0] == "warm"
                ],
                [2, 10, 20, 100],
            )

    def test_only_the_child_loopback_listener_is_eligible(self):
        with tempfile.TemporaryDirectory() as temp:
            proc = Path(temp)
            (proc / "fd").mkdir()
            (proc / "net").mkdir()
            (proc / "fd/1").symlink_to("socket:[123]")
            tcp = proc / "net/tcp"
            tcp.write_text("header\n0: 0100007F:1000 - 0A - - - - - 456\n")
            self.assertIsNone(bench.listener(proc))
            tcp.write_text("header\n0: 0100007F:2000 - 0A - - - - - 123\n")
            self.assertEqual(bench.listener(proc), 8192)
            tcp.write_text("header\n0: 00000000:2000 - 0A - - - - - 123\n")
            with self.assertRaises(RuntimeError):
                bench.listener(proc)

    def test_wrong_tenant_success_fails_even_if_the_payload_is_valid(self):
        with patch.object(bench.http.client, "HTTPConnection") as conn:
            response = conn.return_value.getresponse.return_value
            response.status = 200
            response.read.return_value = b'{"sessions":[]}'
            with self.assertRaisesRegex(RuntimeError, "expected 401"):
                bench.request(
                    8000, {"host": "a.invalid"}, bench.TIMELINE, "wrong", expected=401
                )

    @unittest.skipUnless(
        Path("/proc/self/smaps_rollup").exists(), "requires Linux procfs"
    )
    def test_live_descriptor_proof_refuses_missing_or_open_catalogs(self):
        proc = Path("/proc/self")
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp).resolve()
            tenant = bench.create_tenants(root, 1, 15)
            catalog = root / tenant[0]["subdomain"] / "longhouse-live.db"
            with self.assertRaises(RuntimeError):
                bench.measure(proc, root, tenant, 0)
            with catalog.open("wb"):
                warm = bench.measure(proc, root, tenant, 0)
                self.assertGreater(warm["pss_kib"], 0)
                self.assertEqual(warm["open_catalogs"], 1)
                with self.assertRaises(RuntimeError):
                    bench.measure(proc, root, [], 0)
            self.assertEqual(bench.measure(proc, root, [], 0)["open_catalogs"], 0)

    def test_cleanup_and_secrets_on_failed_run(self):
        with tempfile.TemporaryDirectory() as temp:
            root = Path(temp)
            args = Mock(
                scratch_parent=root,
                runtime=Path(sys.executable),
                counts=[1, 2],
                idle_seconds=15,
            )

            def fail(child, scratch, tenants, _args):
                manifest = scratch / "manifest.json"
                self.assertEqual(manifest.stat().st_mode & 0o777, 0o600)
                self.assertEqual(json.loads(manifest.read_text())["tenants"], tenants)
                self.assertNotEqual(tenants[0]["jwt_secret"], tenants[1]["jwt_secret"])
                raise RuntimeError("injected failure")

            with (
                patch.object(bench.subprocess, "Popen") as popen,
                patch.object(bench, "run", side_effect=fail),
                patch.dict(os.environ, {"TEST_SECRET": "do not inherit"}),
                contextlib.redirect_stdout(io.StringIO()) as stdout,
            ):
                child = popen.return_value
                child.poll.return_value = None
                with self.assertRaisesRegex(RuntimeError, "injected failure"):
                    bench.benchmark(args)
                self.assertEqual(stdout.getvalue(), "")
                self.assertNotIn("TEST_SECRET", popen.call_args.kwargs["env"])
                child.terminate.assert_called_once()
                child.wait.assert_called_once()
                self.assertEqual(list(root.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
