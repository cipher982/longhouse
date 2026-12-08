#!/usr/bin/env python3
"""scripts/ops/prove.py cell names: which Cursor cells run (against the fake cursor-agent) and which are refused."""

from __future__ import annotations

import importlib.util
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("prove", ROOT / "scripts/ops/prove.py")
prove = importlib.util.module_from_spec(spec)
sys.modules["prove"] = prove
spec.loader.exec_module(prove)


def test_cursor_reply_steer_and_slash_cells_run() -> None:
    for cell, scenario in (
        ("cursor/console", "long_reply"),
        ("cursor/helm:steer", "steer"),
        ("cursor/helm:slash_command", "slash_command"),
    ):
        kind, info = prove.classify(cell)
        assert kind == "tt", (cell, info)
        assert info["provider"] == "cursor" and info["scenario"] == scenario


def test_cursor_scenarios_not_proven_on_the_fake_are_refused_by_name() -> None:
    kind, info = prove.classify("cursor/helm:thinking")
    assert kind == "bad" and "fake CLI" in info["reason"] and "steer" in info["reason"]
    assert prove.classify("web/cursor/helm:tool")[0] == "bad"


def test_cursor_cells_install_no_provider() -> None:
    # The fake is the repo's own file: a run with only Cursor cells installs nothing from the pins.
    assert "cursor" in prove.TT_FAKE_PROVIDERS


if __name__ == "__main__":
    tests = [v for k, v in globals().items() if k.startswith("test_") and callable(v)]
    for t in tests:
        t()
    print(f"prove-cells tests passed ({len(tests)} scenarios)")
