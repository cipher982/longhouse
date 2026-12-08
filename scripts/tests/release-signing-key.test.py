#!/usr/bin/env python3
"""Every pinned copy of the release signing public key is the canonical one.

The installer, the engine's self-update and the wheel's runtime-artifact fetcher each pin the public key that
signs local-runtime-checksums.txt, inline, because each ships on its own (install.sh is served alone, the engine
and the wheel are separate builds). config/release-signing-public-key.pem is the canonical copy. Rotating the key
means changing all four and signing new releases with the new private key.
"""

from __future__ import annotations

import re
import unittest
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
PEM = re.compile(r"-----BEGIN PUBLIC KEY-----\n[A-Za-z0-9+/=\n]+?-----END PUBLIC KEY-----")


def pinned(path: str, prefix: str) -> str:
    text = (ROOT / path).read_text(encoding="utf-8")
    start = text.index(prefix) + len(prefix)
    match = PEM.match(text, start)
    if match is None:
        raise AssertionError(f"{path}: no PEM public key right after {prefix!r}")
    return match.group(0)


class ReleaseSigningKeyTest(unittest.TestCase):
    def test_every_copy_matches_the_canonical_key(self):
        canonical = (ROOT / "config/release-signing-public-key.pem").read_text(encoding="utf-8").strip()
        self.assertRegex(canonical, PEM)
        copies = {
            "scripts/install.sh": pinned("scripts/install.sh", "RELEASE_SIGNING_PUBLIC_KEY='"),
            "engine/src/update.rs": pinned("engine/src/update.rs", 'const RELEASE_SIGNING_PUBLIC_KEY_PEM: &str = "'),
            "server/zerg/services/runtime_artifacts.py": pinned(
                "server/zerg/services/runtime_artifacts.py", 'RELEASE_SIGNING_PUBLIC_KEY_PEM = b"""'
            ),
        }
        for path, copy in copies.items():
            self.assertEqual(copy, canonical, path)

    def test_the_release_workflow_signs_with_the_same_public_key(self):
        workflow = (ROOT / ".github/workflows/local-runtime-release.yml").read_text(encoding="utf-8")
        self.assertIn("config/release-signing-public-key.pem", workflow)
        self.assertIn("local-runtime-checksums.txt.sig", workflow)


if __name__ == "__main__":
    unittest.main()
