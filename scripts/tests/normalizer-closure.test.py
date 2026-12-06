#!/usr/bin/env python3
"""normalizer_closure.py against this repo's real engine: the hosted normalizer's inputs are a strict subset."""

from __future__ import annotations

import subprocess
import sys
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


if __name__ == "__main__":
    unittest.main()
