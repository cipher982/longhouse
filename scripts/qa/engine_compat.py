#!/usr/bin/env python3
"""`make engine-compat`: the previous released engine and facade against this checkout's server.

Downloads the newest release that is not the candidate's own (the host has the network; the test guest does not),
runs scripts/qa/engine-compat-suite.sh in the isolated test container with those binaries
(test-isolation.py --target test-engine-compat --previous-release DIR), and writes
.build/engine-compat/receipt.json from what came back (engine_compat_receipt.py).

Exit 0 when the receipt says passed, or skipped because no previous release exists for this platform; 1 otherwise.
"""

from __future__ import annotations

import platform
import re
import shutil
import subprocess
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
OUT = ROOT / ".build" / "engine-compat"
RECEIPT_LINE = re.compile(r"\[test-isolation\] receipt: (\S+)")


def receipt_args(*extra: str) -> list[str]:
    return [sys.executable, str(ROOT / "scripts/qa/engine_compat_receipt.py"), "--metadata", str(OUT / "previous.json"),
            "--output", str(OUT / "receipt.json"), *extra]


def main() -> int:
    shutil.rmtree(OUT, ignore_errors=True)
    release = OUT / "release"
    release.mkdir(parents=True)
    downloaded = subprocess.run([
        sys.executable, str(ROOT / "scripts/qa/download_previous_engine.py"),
        "--output", str(release / "longhouse-engine"), "--facade-output", str(release / "longhouse"),
        # The suite runs in a Linux guest of this host's architecture (a Mac runs linux-arm64).
        "--platform", "linux-arm64" if platform.machine().lower() in ("arm64", "aarch64") else "linux-x64",
        "--metadata", str(OUT / "previous.json"),
    ])
    if downloaded.returncode == 3:
        print("engine-compat: skipped, no previous released engine for this platform")
        return subprocess.run(receipt_args()).returncode
    if downloaded.returncode != 0:
        return downloaded.returncode
    proc = subprocess.Popen(
        [sys.executable, str(ROOT / "scripts/qa/test-isolation.py"), "--target", "test-engine-compat",
         "--previous-release", str(release), "--timeout", "1800"],
        cwd=ROOT, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
    )
    receipt_dir = None
    assert proc.stdout is not None
    for line in proc.stdout:
        print(line, end="", flush=True)
        found = RECEIPT_LINE.search(line)
        if found:
            receipt_dir = Path(found.group(1)).parent
    suite_status = proc.wait()
    shipping = lifecycle = None
    if receipt_dir is not None:
        for candidate in receipt_dir.glob("files/*/engine-compat"):
            shipping = (candidate / "shipping.xml") if (candidate / "shipping.xml").exists() else shipping
            lifecycle = (candidate / "lifecycle.log") if (candidate / "lifecycle.log").exists() else lifecycle
    extra = (["--junit", str(shipping)] if shipping else []) + (["--lifecycle-log", str(lifecycle)] if lifecycle else [])
    receipt_status = subprocess.run(receipt_args(*extra)).returncode
    if suite_status != 0:
        print(f"engine-compat: the suite exited {suite_status}", file=sys.stderr)
    return 1 if (suite_status or receipt_status) else 0


if __name__ == "__main__":
    sys.exit(main())
