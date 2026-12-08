#!/usr/bin/env python3
"""scripts/ci/provider_live_turns.py: the Cursor live turn's command, and a missing key failing the cell instead of skipping it.

No real provider runs here: the Cursor CLI on PATH is a stub that runs the command the prompt names and prints its output.
"""

from __future__ import annotations

import importlib.util
import json
import os
import subprocess
import sys
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
SCRIPT = ROOT / "scripts/ci/provider_live_turns.py"
spec = importlib.util.spec_from_file_location("provider_live_turns", SCRIPT)
live = importlib.util.module_from_spec(spec)
spec.loader.exec_module(live)

STUB = r"""#!/usr/bin/env python3
import json, os, re, subprocess, sys
from pathlib import Path
prompt = sys.argv[-1]
Path("stub.json").write_text(json.dumps({"argv": sys.argv[1:], "key": os.environ.get("CURSOR_API_KEY")}))
command = re.search(r"run exactly this command: (.*)", prompt).group(1)
print(subprocess.run(["bash", "-c", command], capture_output=True, text=True).stdout.strip())
"""


def run(env_extra: dict[str, str], tmp: Path) -> tuple[subprocess.CompletedProcess, dict, dict | None]:
    bin_dir, log = tmp / "bin", tmp / "runs/cursor/work/stub.json"  # the stub runs in the turn's work directory
    bin_dir.mkdir(exist_ok=True)
    (bin_dir / "cursor-agent").write_text(STUB)
    (bin_dir / "cursor-agent").chmod(0o755)
    env = {k: v for k, v in os.environ.items() if k not in ("CURSOR_API_KEY", "CONSOLE_QA_CURSOR_MODEL")}
    env.update({"PATH": f"{bin_dir}:{env['PATH']}", **env_extra})
    report = tmp / "report.json"
    done = subprocess.run(
        [sys.executable, str(SCRIPT), str(tmp / "runs"), "--providers", "cursor", "--report", str(report)],
        env=env,
        capture_output=True,
        text=True,
        timeout=120,
    )
    return done, json.loads(report.read_text()), json.loads(log.read_text()) if log.exists() else None


def test_cursor_is_a_live_turn_provider_with_its_transcripts_under_dot_cursor() -> None:
    assert live.TRANSCRIPTS["cursor"] == ".cursor"


def test_an_unset_or_blank_cursor_key_fails_the_cell_without_running_the_cli() -> None:
    for extra in ({}, {"CURSOR_API_KEY": "  "}):
        with tempfile.TemporaryDirectory() as raw:
            done, report, stub = run(extra, Path(raw))
            assert done.returncode == 1, done.stdout + done.stderr
            assert report == {"cursor": "CURSOR_API_KEY is not set"}, report
            assert "cursor: FAILED: CURSOR_API_KEY is not set" in done.stdout
            assert stub is None, "the CLI ran without a key"


def test_cursor_turn_runs_headless_with_the_key_in_its_environment_then_the_census() -> None:
    with tempfile.TemporaryDirectory() as raw:
        done, report, stub = run({"CURSOR_API_KEY": "key-from-env", "CONSOLE_QA_CURSOR_MODEL": "some-model"}, Path(raw))
        assert stub is not None
        argv = stub["argv"]
        assert argv[:7] == ["--print", "--output-format", "text", "--force", "--trust", "--sandbox", "disabled"], argv
        assert argv[7:9] == ["--model", "some-model"], argv
        assert stub["key"] == "key-from-env" and "key-from-env" not in argv
        # The stub's reply holds the hash, so the turn passed; it wrote no transcript, so the census is what fails.
        assert report == {"cursor": "transcript census exit 2"}, report
        assert "no transcript files found" in done.stdout.lower()


def test_cursor_model_is_optional() -> None:
    os.environ.pop("CONSOLE_QA_CURSOR_MODEL", None)
    os.environ["CURSOR_API_KEY"] = "k"
    try:
        argv, extra = live.command("cursor", "a prompt", Path("/nonexistent"))
    finally:
        del os.environ["CURSOR_API_KEY"]
    assert "--model" not in argv and argv[-1] == "a prompt" and extra == {"CURSOR_API_KEY": "k"}


def test_an_unknown_provider_is_named() -> None:
    with tempfile.TemporaryDirectory() as raw:
        done = subprocess.run(
            [sys.executable, str(SCRIPT), str(Path(raw) / "runs"), "--providers", "nope"],
            capture_output=True,
            text=True,
            timeout=60,
        )
    assert done.returncode == 1 and "no live turn for provider 'nope'" in done.stdout


if __name__ == "__main__":
    tests = [v for k, v in globals().items() if k.startswith("test_") and callable(v)]
    for test in tests:
        test()
    print(f"provider-live-turns tests passed ({len(tests)} scenarios)")
