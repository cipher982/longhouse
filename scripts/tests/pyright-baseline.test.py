#!/usr/bin/env python3
"""Unit and integration tests for scripts/ci/check_pyright_baseline.py."""

from __future__ import annotations

import importlib.util
import json
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts" / "ci" / "check_pyright_baseline.py"

spec = importlib.util.spec_from_file_location("check_pyright_baseline", SCRIPT)
assert spec is not None and spec.loader is not None
pb = importlib.util.module_from_spec(spec)
sys.modules["check_pyright_baseline"] = pb
spec.loader.exec_module(pb)


def _git(cwd: Path, *args: str) -> str:
    done = subprocess.run(
        ["git", "-C", str(cwd), *args],
        capture_output=True,
        text=True,
        check=True,
    )
    return done.stdout.strip()


def _baseline_json(counts: dict[str, int]) -> str:
    files = {
        path: [{"code": "reportArgumentType", "range": {"startColumn": 1, "endColumn": 2, "lineCount": 1}}] * count
        for path, count in counts.items()
    }
    return json.dumps({"files": files}, indent=4) + "\n"


def _write_baseline(repo: Path, counts: dict[str, int]) -> None:
    path = repo / pb.BASELINE_PATH
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(_baseline_json(counts), encoding="utf-8")


class ParseBaselineTests(unittest.TestCase):
    def test_parses_valid_baseline_and_totals(self) -> None:
        counts = pb.parse_baseline(_baseline_json({"./zerg/a.py": 2, "./zerg/b.py": 3}))
        self.assertEqual(counts, {"./zerg/a.py": 2, "./zerg/b.py": 3})
        self.assertEqual(pb.total_diagnostics(counts), 5)

    def test_rejects_malformed_baselines(self) -> None:
        for bad in [
            "{not json",
            "[]",
            "{}",
            '{"files": []}',
            '{"files": {"./zerg/a.py": "not-a-list"}}',
            '{"files": {"./zerg/a.py": [123]}}',
        ]:
            with self.subTest(bad=bad):
                with self.assertRaises(ValueError):
                    pb.parse_baseline(bad)


class EvaluateBaselineTests(unittest.TestCase):
    def test_equal_or_smaller_passes(self) -> None:
        base = {"./zerg/a.py": 2, "./zerg/b.py": 3}
        self.assertEqual(pb.evaluate_baseline(base, base, "HEAD~1"), [])
        self.assertEqual(pb.evaluate_baseline({"./zerg/a.py": 1, "./zerg/b.py": 3}, base, "HEAD~1"), [])
        # Moving a diagnostic across files with net <= 0 still satisfies total <= base
        self.assertEqual(pb.evaluate_baseline({"./zerg/a.py": 0, "./zerg/c.py": 5}, base, "HEAD~1"), [])

    def test_growth_fails_with_per_file_deltas(self) -> None:
        base = {"./zerg/a.py": 2, "./zerg/b.py": 3}
        grown = {"./zerg/a.py": 4, "./zerg/b.py": 3, "./zerg/c.py": 1}
        problems = pb.evaluate_baseline(grown, base, "origin/main")
        self.assertEqual(len(problems), 1)
        self.assertIn("grew: 8 diagnostics vs 5 in origin/main (+3)", problems[0])
        self.assertIn("+2 ./zerg/a.py (2 -> 4)", problems[0])
        self.assertIn("+1 ./zerg/c.py (0 -> 1)", problems[0])


class CliAndGitRatchetTests(unittest.TestCase):
    def test_base_ratchet_enforces_shrink_only_across_commits(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            repo = Path(tmp)
            _git(repo, "init", "-q")
            _git(repo, "config", "user.email", "test@example.com")
            _git(repo, "config", "user.name", "Test")

            # Initial commit before baseline existed
            (repo / "README.md").write_text("init\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "pre-baseline")
            pre_sha = _git(repo, "rev-parse", "HEAD")

            # Base commit with baseline
            _write_baseline(repo, {"./zerg/a.py": 2, "./zerg/b.py": 3})
            _git(repo, "add", ".")
            _git(repo, "commit", "-q", "-m", "base")
            base_sha = _git(repo, "rev-parse", "HEAD")

            # Pre-baseline base skips cleanly
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(repo), "--base", pre_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("skipping the only-shrinks comparison", done.stdout)

            # Equal count passes against --base
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("pyright baseline: OK (5 diagnostics vs 5", done.stdout)

            # Shrinking baseline passes against --base
            _write_baseline(repo, {"./zerg/a.py": 1, "./zerg/b.py": 3})
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)
            self.assertIn("delta -1", done.stdout)

            # Growing baseline fails loudly against --base
            _write_baseline(repo, {"./zerg/a.py": 2, "./zerg/b.py": 4})
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(repo), "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("grew: 6 diagnostics vs 5", done.stderr)

            # --rev checks the committed base snapshot even with a dirty working tree
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "check", "--root", str(repo), "--rev", base_sha, "--base", base_sha],
                capture_output=True,
                text=True,
            )
            self.assertEqual(done.returncode, 0, done.stderr)

            # Unknown --base fails loudly
            done = subprocess.run(
                [sys.executable, str(SCRIPT), "--root", str(repo), "--base", "deadbeefdeadbeef"],
                capture_output=True,
                text=True,
            )
            self.assertNotEqual(done.returncode, 0)
            self.assertIn("not a commit", done.stderr)

    def test_makefile_ci_and_real_repo_wiring(self) -> None:
        makefile = (ROOT / "Makefile").read_text(encoding="utf-8")
        target = makefile.split("validate-python-types: ##")[1].split("\n\n")[0]
        self.assertIn("scripts/tests/pyright-baseline.test.py", target)
        self.assertIn("scripts/ci/check_pyright_baseline.py", target)
        self.assertIn("--threads 1", target)
        self.assertIn("--baselinemode=discard", target)

        workflow = (ROOT / ".github" / "workflows" / "contract-first-ci.yml").read_text(encoding="utf-8")
        self.assertIn("python3 scripts/ci/check_pyright_baseline.py --base FETCH_HEAD", workflow)
        self.assertIn("python3 scripts/ci/check_backend_boundaries.py check --base FETCH_HEAD", workflow)

        done = subprocess.run(
            [sys.executable, str(SCRIPT), "--root", str(ROOT)],
            capture_output=True,
            text=True,
        )
        self.assertEqual(done.returncode, 0, done.stderr)
        self.assertIn("pyright baseline: OK", done.stdout)


if __name__ == "__main__":
    unittest.main()
