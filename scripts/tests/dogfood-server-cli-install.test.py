#!/usr/bin/env python3
"""dogfood-refresh installs longhouse-server from the exact checkout, with its UI.

Sources the real dogfood-runtime.sh and runs install_server_cli_from_source in a
fixture repo with fake build tools. Package and install the archive under a scratch home.
"""

from __future__ import annotations

import os
import shutil
import subprocess
import tempfile
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]

FAKE_BUN = """#!/usr/bin/env bash
echo "bun $* @ $(pwd -P)" >> "$FIXTURE_LOG"
if [[ "$1" == run && "$2" == build ]]; then mkdir -p dist && echo built > dist/index.html; fi
"""

FAKE_CARGO = """#!/usr/bin/env bash
echo "cargo $*" >> "$FIXTURE_LOG"
mkdir -p "$CARGO_TARGET_DIR/ci"
cp "$HOME/.local/bin/normalizer" "$CARGO_TARGET_DIR/ci/longhouse-server"
"""


class ServerCliInstallTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix="longhouse-server-cli-install-")
        self.root = Path(self.tmp.name).resolve()
        self.repo = self.root / "repo"
        (self.repo / "scripts" / "dev").mkdir(parents=True)
        (self.repo / "scripts" / "build").mkdir(parents=True)
        (self.repo / "server").mkdir()
        (self.repo / "web" / "src").mkdir(parents=True)
        shutil.copyfile(ROOT / "scripts" / "dev" / "dogfood-runtime.sh", self.repo / "scripts" / "dev" / "dogfood-runtime.sh")
        (self.repo / "scripts" / "build" / "generate_build_identity.py").write_text("")
        self.bin = self.root / "bin"
        self.bin.mkdir()
        for dest in ("runtime-host", "config", "schemas/transcript_shapes", ".build", "scripts/release"):
            (self.repo / dest).mkdir(parents=True)
        for asset in ("scripts/install.sh", "scripts/release/package-runtime-host.sh"):
            shutil.copyfile(ROOT / asset, self.repo / asset)
        for asset in (".build/build-identity.json", "config/models.json"):
            (self.repo / asset).write_text("{}")
        (self.repo / "scripts/build/cargo.py").write_text(
            'from pathlib import Path\nprint(Path.home() / ".local/bin/normalizer")\n')
        for name, body in (("bun", FAKE_BUN), ("cargo", FAKE_CARGO), ("git", "#!/bin/bash\necho abcdef123456\n")):
            (self.bin / name).write_text(body)
            (self.bin / name).chmod(0o755)
        self.home = self.root / "home"
        (self.home / ".local" / "bin").mkdir(parents=True)
        normalizer = self.home / ".local/bin/normalizer"
        normalizer.write_text('#!/bin/bash\necho "$FRONTEND_DIST_DIR"\n')
        normalizer.chmod(0o755)
        self.log = self.root / "calls.log"

    def tearDown(self):
        self.tmp.cleanup()

    def install(self) -> list[str]:
        env = dict(os.environ, PATH=f"{self.bin}:{os.environ['PATH']}", HOME=str(self.home),
                   FIXTURE_LOG=str(self.log), LONGHOUSE_DOGFOOD_RUNTIME_SOURCE_ONLY="1")
        script = self.repo / "scripts" / "dev" / "dogfood-runtime.sh"
        result = subprocess.run(["bash", "-c", f'source "{script}"; install_server_cli_from_source'],
                                env=env, capture_output=True, text=True, timeout=60)
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        return self.log.read_text().splitlines()

    def test_native_server_is_installed_with_its_ui(self):
        calls = self.install()
        self.assertTrue(any(call.startswith("bun run build") for call in calls))
        self.assertTrue(any("--bin longhouse-server" in call for call in calls))
        server = self.home / ".local/bin/longhouse-server"
        dist = subprocess.check_output([str(server)], env={"HOME": str(self.home), "PATH": os.environ["PATH"]}, text=True).strip()
        self.assertEqual((Path(dist) / "index.html").read_text().strip(), "built")
        self.assertTrue((self.home / ".local/share/longhouse/runtime/current/longhouse-normalizer").is_file())

    def test_a_current_dist_is_reused(self):
        (self.repo / "web" / "dist").mkdir()
        (self.repo / "web" / "dist" / "index.html").write_text("built")
        calls = self.install()
        self.assertFalse(any(call.startswith("bun") for call in calls), calls)

    def test_a_stale_dist_is_rebuilt(self):
        dist = self.repo / "web" / "dist"
        dist.mkdir()
        (dist / "index.html").write_text("old")
        os.utime(dist / "index.html", (1, 1))
        (self.repo / "web" / "src" / "app.tsx").write_text("changed")
        calls = self.install()
        self.assertTrue(any(call.startswith("bun run build") for call in calls), calls)


if __name__ == "__main__":
    unittest.main()
