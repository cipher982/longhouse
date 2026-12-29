#!/usr/bin/env python3
"""dogfood_target.py: which commit a development machine follows, against a real temporary git repo."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import dogfood_target as dt  # noqa: E402

SERVER = "runtime-host/crates/longhouse-runtime/src/main.rs"


class TargetTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.repo = Path(tmp.name)
        self.shas: dict[str, str] = {}
        self.git("init", "-q", "-b", "main")
        (self.repo / "engine/src").mkdir(parents=True)
        (self.repo / "engine/src/normalizer.rs").write_text("mod storage_v2_shipper;\nfn main() {}\n")
        self.commit("served", "engine/Cargo.toml", "engine/src/daemon/mod.rs", "engine/src/storage_v2_shipper/mod.rs", SERVER)
        self.green: set[str] = set()
        self.lookups = 0
        for target, name, value in (
            (dt.release_plan, "ROOT", self.repo), (dt, "TIP", "main"), (dt, "green_commits", self.green_commits),
        ):
            patch = mock.patch.object(target, name, value)
            patch.start()
            self.addCleanup(patch.stop)

    def git(self, *args) -> str:
        return subprocess.run(["git", "-c", "user.name=t", "-c", "user.email=t@example.com", *args], cwd=self.repo, check=True,
                              capture_output=True, text=True).stdout.strip()

    def commit(self, name: str, *files: str) -> None:
        for file in files:
            (self.repo / file).parent.mkdir(parents=True, exist_ok=True)
            (self.repo / file).write_text(name)
        self.git("add", "-A")
        self.git("commit", "-q", "-m", name)
        self.shas[name] = self.git("rev-parse", "HEAD")

    def green_commits(self) -> set[str]:
        self.lookups += 1
        return {self.shas[name] for name in self.green}

    def follow(self, served: str = "served", current: str = "") -> str:
        answer = dt.target(self.shas[served], self.shas.get(current, ""))
        return next(name for name, sha in self.shas.items() if sha == answer)

    def test_an_engine_only_commit_is_followed_once_its_ci_passes(self):
        self.commit("engine", "engine/src/daemon/mod.rs")
        self.assertEqual(self.follow(), "served")  # red, running or never tested
        self.green = {"engine"}
        self.assertEqual(self.follow(), "engine")

    def test_the_newest_green_commit_wins_over_a_newer_red_one(self):
        for name in ("one", "two", "red"):
            self.commit(name, "engine/src/daemon/mod.rs")
        self.green = {"one", "two"}
        self.assertEqual(self.follow(), "two")

    def test_a_commit_that_changes_the_server_and_everything_after_it_waits_for_the_server(self):
        self.commit("engine", "engine/src/daemon/mod.rs")
        self.commit("server", SERVER)
        self.commit("after", "engine/src/daemon/mod.rs")
        self.green = {"engine", "server", "after"}
        self.assertEqual(self.follow(), "engine")
        self.assertEqual(self.follow(served="server"), "after")

    def test_an_engine_file_built_into_the_server_counts_as_a_server_change(self):
        self.commit("normalizer", "engine/src/storage_v2_shipper/mod.rs")
        self.green = {"normalizer"}
        self.assertEqual(self.follow(), "served")

    def test_a_later_look_never_goes_back(self):
        self.commit("one", "engine/src/daemon/mod.rs")
        self.commit("two", "engine/src/daemon/mod.rs")
        self.green = {"one"}  # two's CI was rerun and failed after a machine installed it
        self.assertEqual(self.follow(current="two"), "two")

    def test_commits_that_install_nothing_cost_no_github_request(self):
        self.commit("docs", "docs/a.md")
        self.assertEqual(self.follow(), "served")
        self.assertEqual(self.lookups, 0)

    def test_a_failed_lookup_keeps_the_current_commit_or_the_served_one(self):
        self.commit("one", "engine/src/daemon/mod.rs")
        self.commit("two", "engine/src/daemon/mod.rs")
        for current, expected in (("one", "one"), ("", "served")):
            with mock.patch.object(dt, "green_commits", side_effect=RuntimeError("gh is down")), mock.patch("builtins.print") as out:
                self.assertEqual(dt.main(["--served", self.shas["served"], "--current", self.shas.get(current, "")]), 0)
            self.assertEqual(out.call_args_list[-1].args, (self.shas[expected],))


if __name__ == "__main__":
    unittest.main()
