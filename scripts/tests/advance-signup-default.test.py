#!/usr/bin/env python3
"""Contracts for advance_signup_default.py: which commit the new-signup default moves to. No network."""

from __future__ import annotations

import importlib.util
import sys
import unittest
from datetime import datetime
from datetime import timedelta
from datetime import timezone
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
SPEC = importlib.util.spec_from_file_location("advance_signup_default", ROOT / "scripts" / "ops" / "advance_signup_default.py")
assert SPEC and SPEC.loader
advance = importlib.util.module_from_spec(SPEC)
sys.modules["advance_signup_default"] = advance
SPEC.loader.exec_module(advance)

NOW = datetime(2026, 12, 6, 12, 0, tzinfo=timezone.utc)
RELEASE_RUN = {"path": ".github/workflows/release.yml", "repository": {"full_name": advance.plan.REPO}}


class Receipt:
    def __init__(self, run_id: int, body: dict) -> None:
        self.run_id, self.attempt, self.body = run_id, 1, body

    def json(self, name: str) -> dict:
        return self.body


class Store:
    def __init__(self, by_sha: dict[str, dict[str, Receipt]]) -> None:
        self.by_sha = by_sha

    def instances(self, kind: str, subject: str):
        receipt = self.by_sha.get(subject, {}).get(kind)
        return [receipt] if receipt else []


def problems(sha, *, receipts, soak_hours_ago=30.0, served="f" * 40, ci="success"):
    deployments = [{"source_sha": sha, "status": "success", "completed_at": (NOW - timedelta(hours=soak_hours_ago)).isoformat()}]
    return advance.candidate_problems(
        sha, soak_hours=24, now=NOW, store=Store({sha: receipts}),
        github=lambda *a: RELEASE_RUN, deployments=deployments, served=served,
        is_ancestor=lambda older, newer: True, ci_state=lambda _s: ci,
    )


CANARY_OK = {"canary": Receipt(1, {"verdict": "passed"})}


class CandidateTests(unittest.TestCase):
    def test_canary_alone_is_enough_when_release_ran_no_qa(self):
        self.assertEqual(problems("a" * 40, receipts=CANARY_OK), [])

    def test_a_failed_qa_or_compat_receipt_blocks(self):
        bad_qa = {**CANARY_OK, "hosted-qa": Receipt(2, {"verdict": "failed"})}
        self.assertTrue(any("hosted-qa" in p for p in problems("a" * 40, receipts=bad_qa)))
        bad_compat = {**CANARY_OK, "engine-compat": Receipt(3, {"result": "failed"})}
        self.assertTrue(any("engine-compat" in p for p in problems("a" * 40, receipts=bad_compat)))

    def test_missing_canary_unsoaked_or_red_ci_block(self):
        self.assertTrue(any("canary" in p for p in problems("a" * 40, receipts={})))
        self.assertTrue(any("of 24" in p for p in problems("a" * 40, receipts=CANARY_OK, soak_hours_ago=3)))
        self.assertTrue(any("no green CI" in p for p in problems("a" * 40, receipts=CANARY_OK, ci="pending")))

    def test_a_receipt_from_another_workflow_does_not_count(self):
        result = advance.candidate_problems(
            "a" * 40, soak_hours=24, now=NOW, store=Store({"a" * 40: CANARY_OK}),
            github=lambda *a: {"path": ".github/workflows/other.yml", "repository": {"full_name": advance.plan.REPO}},
            deployments=[{"source_sha": "a" * 40, "status": "success", "completed_at": (NOW - timedelta(hours=30)).isoformat()}],
            served="f" * 40, is_ancestor=lambda o, n: True, ci_state=lambda _s: "success",
        )
        self.assertTrue(any("canary" in p for p in result))


class LegacyReceiptTests(unittest.TestCase):
    """The canary receipt of release run 47714219851 was stored as canary-receipt.json (the name before 56c6a4ef) and
    has no receipt.json; that crashed the whole scan."""

    def setUp(self):
        sys.path.insert(0, str(Path(__file__).resolve().parent))
        from fake_s3 import BUCKET, PREFIX, FakeS3

        self.fake = FakeS3()
        self.fake.__enter__()
        self.addCleanup(self.fake.__exit__)
        self.store = advance.ci_receipts.ReceiptStore(advance.ci_receipts.S3(self.fake.endpoint, BUCKET, "ak", "sk"), PREFIX)

    def check(self, sha, store=None):
        deployments = [{"source_sha": sha, "status": "success", "completed_at": (NOW - timedelta(hours=30)).isoformat()}]
        return advance.candidate_problems(
            sha, soak_hours=24, now=NOW, store=store or self.store, github=lambda *a: RELEASE_RUN, deployments=deployments,
            served="f" * 40, is_ancestor=lambda o, n: True, ci_state=lambda _s: "success",
        )

    def put(self, sha, name, data, run_id):
        self.store.put("canary", sha, {name: data}, identity={"run_id": str(run_id), "run_attempt": "1"})

    def test_a_legacy_named_receipt_only_disqualifies_its_own_commit(self):
        self.put("a" * 40, "canary-receipt.json", b'{"verdict":"passed"}', 11)
        self.put("b" * 40, "receipt.json", b'{"verdict":"passed"}', 12)
        bad = self.check("a" * 40)
        self.assertTrue(any("unreadable canary receipt" in p and "has no receipt.json" in p for p in bad), bad)
        self.assertEqual(self.check("b" * 40), [])

    def test_choose_skips_the_commit_and_takes_an_older_good_one(self):
        self.put("a" * 40, "canary-receipt.json", b"{}", 11)
        self.put("b" * 40, "receipt.json", b'{"verdict":"passed"}', 12)
        sha, notes = advance.choose(["a" * 40, "b" * 40], current_sha=None, is_ancestor=lambda o, n: False, check=self.check)
        self.assertEqual(sha, "b" * 40)
        self.assertEqual(len(notes), 1)

    def test_a_malformed_body_is_skipped_too(self):
        self.put("a" * 40, "receipt.json", b"not json", 11)
        self.put("c" * 40, "receipt.json", b"[1]", 13)
        for sha in ("a" * 40, "c" * 40):
            self.assertTrue(any("unreadable canary receipt" in p for p in self.check(sha)))

    def test_an_unreachable_store_still_fails_loudly(self):
        class Down:
            def instances(self, kind, subject):
                raise advance.ci_receipts.ReceiptError("receipt store unreachable")

        with self.assertRaises(advance.ci_receipts.ReceiptError):
            self.check("a" * 40, store=Down())


class CiTests(unittest.TestCase):
    def test_a_green_later_commit_covers_an_older_commit_whose_run_was_dropped(self):
        states = {"new": "success", "mid": "pending", "old": "pending"}
        state = advance.green_here_or_later(states.get)
        self.assertEqual([state(s) for s in ("new", "mid", "old")], ["success"] * 3)

    def test_an_older_green_commit_does_not_cover_a_newer_one(self):
        state = advance.green_here_or_later({"new": "pending", "old": "success"}.get)
        self.assertEqual(state("new"), "pending")
        self.assertEqual(state("old"), "success")


class ChooseTests(unittest.TestCase):
    def test_takes_the_newest_passing_commit_newer_than_the_pointer(self):
        order = ["e", "d", "c", "b", "a"]
        ancestor = lambda o, n: (o, n) in {("a", "c"), ("b", "c")} or o == n
        sha, notes = advance.choose(
            order, current_sha="c", is_ancestor=ancestor, check=lambda s: [] if s == "d" else ["not soaked"]
        )
        self.assertEqual(sha, "d")
        self.assertEqual(len(notes), 1)  # e was tried and refused

    def test_stops_at_the_pointers_own_commit(self):
        seen = []
        sha, _ = advance.choose(
            ["e", "c", "b"], current_sha="c", is_ancestor=lambda o, n: o == "b",
            check=lambda s: seen.append(s) or ["no"],
        )
        self.assertIsNone(sha)
        self.assertEqual(seen, ["e"])

    def test_with_no_pointer_commit_every_candidate_is_considered(self):
        sha, _ = advance.choose(["b", "a"], current_sha=None, is_ancestor=lambda o, n: False,
                                check=lambda s: [] if s == "a" else ["no"])
        self.assertEqual(sha, "a")


if __name__ == "__main__":
    unittest.main()
