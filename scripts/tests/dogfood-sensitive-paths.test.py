#!/usr/bin/env python3
"""Dogfood's fast lane must stay outside sensitive paths across every commit in a range."""

from __future__ import annotations

import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import dogfood_sensitive_paths as classifier  # noqa: E402


class FixtureRepo:
    def __init__(self) -> None:
        self.tmp = tempfile.TemporaryDirectory(prefix="longhouse-dogfood-sensitive-paths-")
        self.path = Path(self.tmp.name)
        self.git("init", "-q")
        self.git("config", "user.email", "fixture@example.com")
        self.git("config", "user.name", "fixture")

    def git(self, *args: str) -> str:
        result = subprocess.run(["git", *args], cwd=self.path, check=True, capture_output=True, text=True)
        return result.stdout.strip()

    def commit(self, files: dict[str, str | None], message: str) -> str:
        for name, content in files.items():
            path = self.path / name
            if content is None:
                path.unlink()
            else:
                path.parent.mkdir(parents=True, exist_ok=True)
                path.write_text(content)
        self.git("add", "--", *files)
        self.git("commit", "-q", "-m", message)
        return self.git("rev-parse", "HEAD")

    def close(self) -> None:
        self.tmp.cleanup()


class DogfoodSensitivePathsTests(unittest.TestCase):
    def setUp(self) -> None:
        self.repo = FixtureRepo()
        self.addCleanup(self.repo.close)
        self.base = self.repo.commit({"README.md": "base\n"}, "base")

    def test_auth_and_migration_changes_never_use_fast_lane(self) -> None:
        docs = self.repo.commit({"README.md": "docs\n"}, "ordinary docs")
        self.assertFalse(classifier.has_sensitive_paths(self.repo.path, self.base, docs))

        auth = self.repo.commit({"runtime-host/crates/longhouse-runtime/src/auth.rs": "token logic\n"}, "auth change")
        self.assertTrue(classifier.has_sensitive_paths(self.repo.path, docs, auth))

        reverted = self.repo.commit({"runtime-host/crates/longhouse-runtime/src/auth.rs": None}, "revert auth change")
        self.assertTrue(classifier.has_sensitive_paths(self.repo.path, auth, reverted))
        self.assertTrue(classifier.has_sensitive_paths(self.repo.path, docs, reverted))

        migration = self.repo.commit({"runtime-host/crates/longhouse-catalogd/src/schema.rs": "migration logic\n"}, "schema change")
        self.assertTrue(classifier.has_sensitive_paths(self.repo.path, reverted, migration))

    def test_module_export_and_metadata_reader_do_not_stop_writes(self) -> None:
        path = classifier.CORE_LIB
        version = "pub const CATALOG_SCHEMA_VERSION: i64 = 5;\n"
        old = self.repo.commit({path: version}, "base")
        new = self.repo.commit({path: "pub mod transcript;\n" + version,
                                "scripts/ops/runtime-schema.py": "# metadata\n"}, "export")
        self.assertEqual(classifier.schema_changes(self.repo.path, old, new), [])
        self.assertTrue(classifier.has_sensitive_paths(self.repo.path, old, new))
        bump = self.repo.commit({path: version.replace("5", "6")}, "version")
        revert = self.repo.commit({path: version}, "restore")
        for head in (bump, revert):
            self.assertIn(path, classifier.schema_changes(self.repo.path, old, head))

    def test_replacing_the_runtime_host_requires_a_recovery_point(self) -> None:
        path = "server/zerg/main.py"
        python_host = self.repo.commit({path: "app = build_app()\n"}, "python")
        rust_host = self.repo.commit({path: None}, "native")
        self.assertEqual(classifier.schema_changes(self.repo.path, python_host, rust_host), [path])

    def test_reader_change_and_marker_deletion_gate(self) -> None:
        path = classifier.READER
        bounds = self.repo.commit({path: '    "minimum_reader_schema_version": 6,\n'}, "reader")
        self.assertIn(path + " (reader bounds)", classifier.schema_changes(self.repo.path, self.base, bounds))
        other = classifier.GENERATION_SCOPE + "src/old.rs"
        gen = self.repo.commit({other: "const IMPORT_GENERATION: i64 = 1;\n"}, "generation")
        gone = self.repo.commit({other: None}, "delete")
        for base in (bounds, gen):
            self.assertIn(other + " (*_GENERATION marker)", classifier.schema_changes(self.repo.path, base, gone))

    def test_every_sensitive_glob_still_matches_a_tracked_path(self) -> None:
        paths, patterns = classifier.load_patterns()
        tracked = classifier.git(ROOT, "ls-files").splitlines()
        unused = [path for path, pattern in zip(paths, patterns)
                  if not any(pattern.fullmatch(name) for name in tracked)]
        self.assertEqual(unused, [], "a path rename must not silently switch off a canary qualification")

    # --- live-preview paths: the commit whose terminal-truth status a promotion needs (not lane-sensitive) ---

    def test_the_newest_commit_touching_a_live_preview_path_is_found_and_none_is_lane_sensitive(self) -> None:
        first = self.repo.commit({"engine/src/pi_print.rs": "a\n"}, "pi print")
        docs = self.repo.commit({"README.md": "docs\n"}, "docs")
        second = self.repo.commit({"server/zerg/services/session_live_previews.py": "b\n"}, "previews")
        later = self.repo.commit({"README.md": "docs2\n"}, "docs again")
        self.assertFalse(classifier.has_sensitive_paths(self.repo.path, self.base, first))
        self.assertEqual(classifier.newest_live_preview_commit(self.repo.path, self.base, later), second)
        self.assertEqual(classifier.newest_live_preview_commit(self.repo.path, self.base, docs), first)
        self.assertIsNone(classifier.newest_live_preview_commit(self.repo.path, second, later))

    def test_a_live_preview_edit_that_is_reverted_still_counts(self) -> None:
        edit = self.repo.commit({"engine/src/codex_exec.rs": "x\n"}, "edit")
        revert = self.repo.commit({"engine/src/codex_exec.rs": None}, "revert")
        self.assertEqual(classifier.newest_live_preview_commit(self.repo.path, self.base, revert), revert)
        self.assertFalse(classifier.has_sensitive_paths(self.repo.path, edit, revert))

    def test_record_released_version_commits_never_need_a_verdict(self) -> None:
        # Cut Release pushes these with the workflow's token, so Terminal Truth never runs on one (2026-12-04:
        # dogfood waited on c7d428dea until the gate timed out).
        change = self.repo.commit({"engine/src/pi_print.rs": "a\n"}, "pi print")
        record = self.repo.commit({"engine/Cargo.toml": "0.1.90\n", "server/pyproject.toml": "0.1.90\n"},
                                  "Record released version 0.1.90")
        later = self.repo.commit({"Makefile": "x\n"}, "makefile")
        self.assertEqual(classifier.newest_live_preview_commit(self.repo.path, self.base, later), change)
        self.assertIsNone(classifier.newest_live_preview_commit(self.repo.path, change, later))
        self.assertIsNone(classifier.newest_live_preview_commit(self.repo.path, change, record))

    def test_the_cli_prints_the_commit_or_nothing_and_exits_2_when_it_cannot_decide(self) -> None:
        touched = self.repo.commit({"engine/src/omp_helm_launcher.rs": "x\n"}, "launcher")
        script = ROOT / "scripts" / "ops" / "dogfood_sensitive_paths.py"
        run = lambda base, head: subprocess.run(  # noqa: E731
            [sys.executable, str(script), "--repo", str(self.repo.path), "live-preview", "--base", base, "--head", head],
            capture_output=True, text=True)
        hit = run(self.base, touched)
        self.assertEqual((hit.returncode, hit.stdout.strip()), (0, touched))
        miss = run(touched, touched)
        self.assertEqual((miss.returncode, miss.stdout), (0, ""))
        self.assertEqual(run("0" * 40, touched).returncode, 2)

    def test_the_live_preview_list_is_a_copy_of_the_workflow_push_filter(self) -> None:
        workflow = (ROOT / ".github" / "workflows" / "terminal-truth.yml").read_text()
        block = workflow.split("    paths:\n", 1)[1].split("\n  workflow_dispatch:", 1)[0]
        pushed = re.findall(r'^\s+- "([^"]+)"$', block, re.M)
        self.assertEqual(classifier.load_live_preview_paths(), pushed)


if __name__ == "__main__":
    unittest.main()
