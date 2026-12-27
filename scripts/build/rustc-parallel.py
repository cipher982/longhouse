#!/usr/bin/env python3
"""RUSTC_WRAPPER for test builds: rustc's parallel front end, for the crates in this repository only.

The engine is one large crate, so its test build waited on one thread of type checking: 120 s against 56 s on an
8-CPU guest, and 106 s against 70 s for the Runtime Host's tests (2026-12-27). The flag is unstable, so nothing that
ships is built with it. A wrapper, not RUSTFLAGS: a changed flag would rebuild the image's compiled dependencies.
Dependencies run rustc untouched, because their build scripts probe it for nightly features, which RUSTC_BOOTSTRAP
turns on. Python, not sh: dash drops CARGO_BIN_EXE_longhouse-engine from the environment.
"""

import os
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def command(argv: list[str], environment: dict[str, str]) -> tuple[list[str], dict[str, str]]:
    package = environment.get("CARGO_MANIFEST_DIR")
    if not package or not Path(package).resolve().is_relative_to(ROOT):
        return argv, environment
    return [*argv, "-Zthreads=8"], {**environment, "RUSTC_BOOTSTRAP": "1"}


if __name__ == "__main__":
    argv, environment = command(sys.argv[1:], dict(os.environ))
    os.execvpe(argv[0], argv, environment)
