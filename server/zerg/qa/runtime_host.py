"""Verifier-owned Runtime Host child process.

Scenarios that judge the product start the pure-Rust Runtime Host
(``longhouse-server serve``) as a child with auth off and an isolated data root,
then talk to it over HTTP. The verifier never imports the product code it judges.
"""

from __future__ import annotations

import os
import shutil
from pathlib import Path

from zerg.qa.repo_root import default_repo_root


def find_longhouse_server_binary(repo_root: Path | None = None) -> Path:
    """Locate the compiled pure-Rust ``longhouse-server`` binary."""

    explicit = os.environ.get("LONGHOUSE_SERVER_BIN", "").strip()
    if explicit:
        candidate = Path(explicit)
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate
        raise RuntimeError(f"LONGHOUSE_SERVER_BIN is set to '{explicit}', which does not exist or is not executable")

    root = repo_root or default_repo_root()
    candidates = (
        root / "runtime-host" / "target" / "ci-test" / "longhouse-server",
        Path("/work/.build/runtime-host-target/ci-test/longhouse-server"),
        root / "runtime-host" / "target" / "release" / "longhouse-server",
        root / "runtime-host" / "target" / "debug" / "longhouse-server",
        Path("/usr/local/bin/longhouse-server"),
    )
    for candidate in candidates:
        if candidate.is_file() and os.access(candidate, os.X_OK):
            return candidate

    on_path = shutil.which("longhouse-server")
    if on_path:
        return Path(on_path)

    checked = "\n".join(f"  - {candidate}" for candidate in candidates)
    raise RuntimeError(f"Rust longhouse-server binary not found. Checked:\n{checked}\nBuild runtime-host or set LONGHOUSE_SERVER_BIN.")
