#!/usr/bin/env python3
"""provider_tool_smoke.py fails a provider that starts and exits 0 without running the tool.

The control for the check itself: a smoke test that passes everything proves nothing. Needs no real provider CLI; the
passing half is proved on real installs by running the script (see its docstring).
"""

from __future__ import annotations

import importlib.util
import os
import stat
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("provider_tool_smoke", ROOT / "scripts/ci/provider_tool_smoke.py")
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)

with tempfile.TemporaryDirectory() as tmp:
    bindir = Path(tmp)
    os.environ["PATH"] = f"{bindir}:/usr/bin:/bin"
    assert smoke.run_provider("pi") == "pi is not on PATH"

    idle = bindir / "pi"
    idle.write_text("#!/bin/sh\necho started\nexit 0\n")
    idle.chmod(idle.stat().st_mode | stat.S_IXUSR)
    why = smoke.run_provider("pi")
    assert why is not None and why.startswith("the tool did not run (exit 0)"), why

print("provider-tool-smoke: ok")
