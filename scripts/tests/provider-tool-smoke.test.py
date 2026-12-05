#!/usr/bin/env python3
"""provider_tool_smoke.py fails a provider that starts and exits 0 without running the tool.

The control for the check itself: a smoke test that passes everything proves nothing. Needs no real provider CLI; the
passing half is proved on real installs by running the script (see its docstring).
"""

from __future__ import annotations

import importlib.util
import json
import os
import stat
import tempfile
import urllib.request
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "provider_tool_smoke", ROOT / "scripts/ci/provider_tool_smoke.py"
)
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

# The scripted model answers a Responses request that offers Codex's freeform `exec` tool with a custom_tool_call carrying the
# JavaScript, not a function_call: without it the smoke could not exercise Codex's code mode.
with tempfile.TemporaryDirectory() as tmp:
    scratch = Path(tmp)
    server, endpoint = smoke.start_model(
        scratch,
        "LHMARK",
        {
            "type": "custom",
            "name": "exec",
            "input": "await tools.exec_command({cmd: 'true'});",
        },
    )
    try:
        request = {
            "model": "mock-model",
            "stream": True,
            "input": [
                {
                    "role": "user",
                    "content": [{"type": "input_text", "text": "LHMARK go"}],
                }
            ],
            "tools": [{"type": "custom", "name": "exec", "description": "js"}],
        }
        body = (
            urllib.request.urlopen(
                urllib.request.Request(
                    f"{endpoint}/v1/responses",
                    json.dumps(request).encode(),
                    {"Content-Type": "application/json"},
                ),
                timeout=20,
            )
            .read()
            .decode()
        )
    finally:
        server.terminate()
        server.wait(timeout=10)
    assert (
        '"type":"custom_tool_call"' in body
        and "response.custom_tool_call_input.done" in body
    ), body[:600]
    assert "function_call" not in body, body[:600]

print("provider-tool-smoke: ok")
