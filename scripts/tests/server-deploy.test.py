#!/usr/bin/env python3
"""Moving a hosted server (server_deploy.py) and choosing what customers get (deploy_customers.py). No network."""

from __future__ import annotations

import contextlib
import io
import os
import sys
import unittest
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import control_plane_api as api  # noqa: E402
import deploy_customers as customers  # noqa: E402
import server_deploy as tool  # noqa: E402

IMAGE, OLD = "ghcr.io/x/longhouse-runtime@sha256:" + "a" * 64, "ghcr.io/x/longhouse-runtime@sha256:" + "b" * 64
NOW = datetime(2026, 12, 24, 12, 0, tzinfo=timezone.utc)
ENV = {"CONTROL_PLANE_URL": "https://control.test", "CONTROL_PLANE_ADMIN_TOKEN": "t"}


class FakeControlPlane:
    """Answers (method, path) in order; anything not expected fails the test."""

    def __init__(self, *answers: tuple) -> None:
        self.answers, self.calls = list(answers), []

    def __call__(self, method: str, path: str, body, timeout) -> tuple[int, object]:
        self.calls.append((method, path, body))
        return self.answers.pop(0)


def deployment(status: str, error: str | None = None) -> dict:
    return {"id": 5, "status": status, "error": error}


def deploy(*answers: tuple, **options) -> tuple[FakeControlPlane, str | None]:
    fake = FakeControlPlane(*answers)
    with mock.patch.dict(os.environ, ENV), mock.patch.object(api, "_once", fake), mock.patch("time.sleep"), \
         contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(io.StringIO()):
        try:
            tool.deploy("canary", image=IMAGE, sha="c" * 40, reason="test", **options)
        except api.ControlPlaneError as exc:
            return fake, str(exc)
    return fake, None


class DeployTests(unittest.TestCase):
    ON_OLD = (200, {"image": OLD, "deployment": None})

    def test_it_asks_and_waits_for_the_end_through_a_control_plane_restart(self) -> None:
        fake, error = deploy(self.ON_OLD, (502, {}), (202, deployment("queued")), (200, deployment("running")), (0, {}),
                             (200, deployment("succeeded")), schema_affecting=True)
        self.assertIsNone(error)
        self.assertEqual(fake.calls[2][:2], ("POST", "/api/servers/canary/deployments"))
        self.assertTrue(fake.calls[2][2]["schema_affecting"])
        self.assertEqual(fake.calls[-1][1], "/api/servers/canary/deployments/5")

    def test_every_other_end_is_an_error_that_says_why(self) -> None:
        for end in (deployment("rolled_back", "tenant a: 503"), deployment("failed", "no such image")):
            _, error = deploy(self.ON_OLD, (202, deployment("queued")), (200, end))
            self.assertIn(end["error"], error)
        self.assertIn("newer deployment", deploy(self.ON_OLD, (202, deployment("queued")), (200, deployment("superseded")))[1])
        self.assertIn("has not run on dogfood", deploy(self.ON_OLD, (409, {"detail": "has not run on dogfood"}))[1])

    def test_a_server_on_the_image_is_left_alone_unless_it_is_leaving_it_or_this_is_a_rollback(self) -> None:
        self.assertEqual(len(deploy((200, {"image": IMAGE, "deployment": deployment("succeeded")}))[0].calls), 1)
        leaving = (200, {"image": IMAGE, "deployment": deployment("running")})
        self.assertIsNone(deploy(leaving, (202, deployment("queued")), (200, deployment("succeeded")))[1])
        fake, error = deploy((202, deployment("succeeded")), rollback=True)
        self.assertIsNone(error)
        self.assertEqual([call[0] for call in fake.calls], ["POST"])


class RetryTests(unittest.TestCase):
    def test_only_what_is_safe_to_repeat_rides_out_a_restart_and_not_forever(self) -> None:
        slept: list[float] = []
        with mock.patch.dict(os.environ, ENV), mock.patch.object(api, "_once", lambda *a: (502, {})), \
             mock.patch("time.sleep", slept.append), contextlib.redirect_stderr(io.StringIO()):
            self.assertEqual(api.call("POST", "/api/x", {}), (502, {}))
            self.assertEqual(slept, [])
            self.assertEqual(api.call("GET", "/api/x"), (502, {}))
        self.assertGreaterEqual(sum(slept), api.RETRY_SECONDS)
        self.assertLess(sum(slept), api.RETRY_SECONDS + api.RETRY_DELAY_MAX)


def soaked(sha: str, hours: float = 30, status: str = "succeeded") -> dict:
    return {"source_sha": sha, "status": status, "image": f"image-{sha}", "finished_at": (NOW - timedelta(hours=hours)).isoformat()}


def evidence(commits: str, *, dogfood=None, receipts=None, green: str | None = None, dogfood_sha: str | None = None, ancestor=True):
    """One letter per commit, newest first. Every commit soaked, green and through the canary unless said otherwise."""
    receipts = {**{("canary", sha): "passed" for sha in commits}, **(receipts or {})}
    return customers.Evidence(
        commits=list(commits), dogfood=[soaked(sha) for sha in commits] if dogfood is None else dogfood,
        dogfood_sha=dogfood_sha or commits[0], now=NOW, verdict=lambda kind, sha: receipts.get((kind, sha)),
        ci_state=lambda sha: "success" if sha in (commits if green is None else green) else "pending",
        is_ancestor=lambda older, newer: ancestor,
    )


class CustomersTests(unittest.TestCase):
    def pick(self, *args, only=None, **kwargs) -> str | None:
        return customers.choose(evidence(*args, **kwargs), only)[0]

    def test_the_newest_ready_commit_wins(self) -> None:
        self.assertEqual(self.pick("dcba"), "d")
        self.assertIsNone(self.pick("dcba", dogfood=[]))
        self.assertEqual(self.pick("dcba", only="b"), "b")

    def test_a_commit_needs_a_day_on_dogfood_from_a_deployment_that_worked(self) -> None:
        rows = [soaked("d", hours=3), soaked("c", status="rolled_back"), soaked("b")]
        self.assertEqual(self.pick("dcba", dogfood=rows), "b")

    def test_dogfood_must_still_run_it_or_a_later_commit(self) -> None:
        self.assertIsNone(self.pick("dc", dogfood_sha="old", ancestor=False))

    def test_green_ci_on_a_later_commit_covers_an_earlier_one_and_not_the_other_way_round(self) -> None:
        self.assertEqual(self.pick("dcba", green="c"), "c")

    def test_the_canary_must_have_passed_for_the_commit_itself(self) -> None:
        self.assertEqual(self.pick("dcba", receipts={("canary", "d"): None, ("canary", "c"): "failed"}), "b")

    def test_a_failed_qa_holds_every_later_commit_until_one_passes(self) -> None:
        for kind in ("hosted-qa", "engine-compat"):
            self.assertEqual(self.pick("dcba", receipts={(kind, "b"): "failed"}), "a")
            self.assertEqual(self.pick("dcba", receipts={(kind, "b"): "failed", (kind, "c"): "superseded"}), "a")
            self.assertEqual(self.pick("dcba", receipts={(kind, "b"): "failed", (kind, "c"): "passed"}), "d")

    def test_only_a_receipt_of_this_repositorys_release_counts(self) -> None:
        class Receipt:
            def __init__(self, run_id, body):
                self.run_id, self.body = run_id, body

            def json(self, name):
                assert name == "receipt.json"
                return self.body

        store = mock.Mock(instances=lambda kind, sha: [Receipt(1, {"verdict": "passed"}), Receipt(2, {"result": "failed"})])
        ours = {"path": ".github/workflows/release.yml", "repository": {"full_name": customers.plan.REPO}}
        foreign = {**ours, "path": ".github/workflows/other.yml"}
        fork = {**ours, "repository": {"full_name": "someone/else"}}
        for first in (foreign, fork):
            github = lambda _api, path, first=first: first if path.endswith("/1") else ours  # noqa: E731
            self.assertEqual(customers.verdict("canary", "x", store=store, github=github), "failed")
        self.assertEqual(customers.verdict("canary", "x", store=store, github=lambda *a: ours), "passed")


if __name__ == "__main__":
    unittest.main()
