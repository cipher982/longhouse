from __future__ import annotations

import subprocess
from pathlib import Path

import pytest

from zerg.qa import managed_claude_live


def test_channel_send_passes_the_isolated_environment_to_the_engine(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    captured: dict[str, object] = {}

    def fake_run(*args: object, **kwargs: object) -> subprocess.CompletedProcess[str]:
        captured["args"] = args
        captured["kwargs"] = kwargs
        return subprocess.CompletedProcess(args=[], returncode=0, stdout="", stderr="")

    monkeypatch.setattr(managed_claude_live.subprocess, "run", fake_run)
    environment = {"HOME": str(tmp_path / "home"), "PATH": "/usr/bin:/bin"}

    result = managed_claude_live.channel_send(
        "11111111-1111-4111-8111-111111111111",
        "hello",
        repo_root=tmp_path,
        env=environment,
    )

    assert result.returncode == 0
    assert captured["kwargs"]["env"] == environment  # type: ignore[index]
