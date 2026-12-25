from __future__ import annotations

from zerg.provider_contract.longhouse_paths import resolve_longhouse_home
from zerg.provider_contract.longhouse_paths import resolve_longhouse_home_from_provider_home


def test_resolve_longhouse_home_maps_provider_dir_to_sibling_longhouse(tmp_path):
    assert resolve_longhouse_home(tmp_path / ".claude") == tmp_path / ".longhouse"


def test_resolve_longhouse_home_preserves_explicit_longhouse_home(tmp_path):
    assert resolve_longhouse_home(tmp_path) == tmp_path


def test_resolve_longhouse_home_uses_claude_env_when_present(tmp_path, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_HOME", raising=False)
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path / ".claude"))

    assert resolve_longhouse_home() == tmp_path / ".longhouse"


def test_resolve_longhouse_home_prefers_longhouse_home_env(tmp_path, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_HOME", str(tmp_path / "custom-home"))
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path / ".claude"))

    assert resolve_longhouse_home() == tmp_path / "custom-home"


def test_resolve_longhouse_home_maps_custom_provider_env_to_sibling_longhouse(tmp_path, monkeypatch):
    monkeypatch.delenv("LONGHOUSE_HOME", raising=False)
    monkeypatch.setenv("CLAUDE_CONFIG_DIR", str(tmp_path / "claude-config"))

    assert resolve_longhouse_home() == tmp_path / ".longhouse"


def test_resolve_longhouse_home_from_provider_home_maps_custom_provider_path(tmp_path):
    assert resolve_longhouse_home_from_provider_home(tmp_path / "claude-config") == tmp_path / ".longhouse"
