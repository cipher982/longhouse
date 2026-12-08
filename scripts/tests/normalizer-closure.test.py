#!/usr/bin/env python3
"""normalizer_closure.py against this repo's real engine: the hosted normalizer's inputs are a strict subset."""

from __future__ import annotations

import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "scripts" / "ops"))
import normalizer_closure as nc  # noqa: E402


class RealEngineTests(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        cls.files = nc.closure(ROOT, "HEAD")

    def test_the_render_path_is_in(self):
        for path in ("engine/src/normalizer.rs", "engine/Cargo.lock", "engine/build.rs",
                     "engine/src/normalize/rebuild.rs", "engine/src/normalize/render.rs", "engine/src/pipeline/parser.rs",
                     "engine/src/state/file_identity.rs"):
            self.assertIn(path, self.files)

    def test_the_machine_agent_is_out(self):
        for path in ("engine/src/main.rs", "engine/src/longhouse.rs", "engine/src/daemon/mod.rs",
                     "engine/src/commands/mod.rs", "engine/src/watcher.rs", "engine/src/storage_v2_shipper/mod.rs",
                     "engine/src/heartbeat.rs", "engine/src/control_channel/mod.rs", "engine/src/state/db.rs", "engine/tests/x.rs", "engine/README.md"):
            self.assertNotIn(path, self.files)

    def test_every_listed_path_exists_in_the_tree(self):
        tree = set(subprocess.run(["git", "-C", str(ROOT), "ls-files", "engine/"], capture_output=True, text=True).stdout.split())
        # Files a closure file includes from outside engine/ are checked by the compiler, not listed here.
        self.assertEqual({f for f in self.files if f.startswith("engine/")} - tree, set())

    def test_every_crate_path_it_reaches_is_declared(self):
        self.assertEqual(nc.missing_modules(ROOT, "HEAD"), [])


class MissingModuleTests(unittest.TestCase):
    """The 2026-12-07 break: a render-path file used `crate::media_upload`, which normalizer.rs did not declare."""

    def repo(self, files: dict[str, str]) -> Path:
        root = Path(tempfile.mkdtemp(prefix="normalizer-closure-"))
        self.addCleanup(subprocess.run, ["rm", "-rf", str(root)])
        for path, text in files.items():
            (root / path).parent.mkdir(parents=True, exist_ok=True)
            (root / path).write_text(text)
        git = ["git", "-C", str(root), "-c", "user.name=t", "-c", "user.email=t@t"]
        subprocess.run([*git, "init", "-q"], check=True)
        subprocess.run([*git, "add", "-A"], check=True)
        subprocess.run([*git, "commit", "-qm", "x"], check=True)
        return root

    ROOT_RS = "mod render;\nmod state { pub mod file_identity; }\nfn helper() {}\nfn main() {}\n"

    def test_an_undeclared_module_is_named_with_the_file_that_uses_it(self):
        repo = self.repo({
            "engine/src/normalizer.rs": self.ROOT_RS,
            "engine/src/render.rs": "use crate::{state::file_identity, media_upload::{a, b}};\nfn f() { crate::helper(); crate::other::x(); }\n",
            "engine/src/state/file_identity.rs": "",
        })
        self.assertEqual(nc.missing_modules(repo, "HEAD"), [
            "engine/src/render.rs: crate::media_upload",
            "engine/src/render.rs: crate::other",
        ])

    def test_an_inline_parent_must_name_the_child_and_test_code_does_not_count(self):
        repo = self.repo({
            "engine/src/normalizer.rs": self.ROOT_RS,
            "engine/src/render.rs": "fn f() { crate::state::db::open(); }\n#[cfg(test)]\nmod tests { use crate::test_support; }\n",
            "engine/src/state/file_identity.rs": "",
        })
        self.assertEqual(nc.missing_modules(repo, "HEAD"), ["engine/src/render.rs: crate::state::db"])


if __name__ == "__main__":
    unittest.main()
