"""`longhouse-server init`: a self-hosted Runtime Host whose secrets and start survive a reboot.

The README's self-host recipe exported three secrets in a shell and ran `serve`
by hand, so a reboot took the timeline down and the restart command then exited
for lack of the secrets.
"""

from __future__ import annotations

import os
import stat

import pytest
from typer.testing import CliRunner

from zerg.cli import server_service
from zerg.cli.main import app


@pytest.fixture
def home(monkeypatch, tmp_path):
    monkeypatch.setenv("LONGHOUSE_HOME", str(tmp_path / ".longhouse"))
    for key in (*server_service.SECRET_KEYS, "LONGHOUSE_PASSWORD"):
        monkeypatch.delenv(key, raising=False)
    return tmp_path / ".longhouse"


def test_init_saves_the_secrets_readable_only_by_the_owner(home, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_PASSWORD", "correct horse")

    result = CliRunner().invoke(app, ["init", "--no-service"])

    assert result.exit_code == 0, result.output
    path = home / "server.env"
    assert stat.S_IMODE(path.stat().st_mode) == 0o600
    values = server_service.read_server_env(path)
    assert set(values) == set(server_service.SECRET_KEYS)
    assert values["LONGHOUSE_PASSWORD_HASH"].startswith("pbkdf2_sha256$")
    assert "correct horse" not in path.read_text()
    assert "longhouse-server serve --host 0.0.0.0 --port 8080" in result.output


def test_init_again_keeps_what_it_saved(home, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_PASSWORD", "first")
    CliRunner().invoke(app, ["init", "--no-service"])
    before = server_service.read_server_env()
    monkeypatch.delenv("LONGHOUSE_PASSWORD")

    result = CliRunner().invoke(app, ["init", "--no-service"])

    assert result.exit_code == 0, result.output
    assert server_service.read_server_env() == before
    assert "Keeping the password and secrets" in result.output


def test_init_adopts_secrets_already_exported_by_the_old_recipe(home, monkeypatch):
    monkeypatch.setenv("LONGHOUSE_PASSWORD_HASH", "pbkdf2_sha256$1$c2FsdA==$aGFzaA==")
    monkeypatch.setenv("JWT_SECRET", "j" * 64)

    result = CliRunner().invoke(app, ["init", "--no-service"])

    assert result.exit_code == 0, result.output
    values = server_service.read_server_env()
    assert values["LONGHOUSE_PASSWORD_HASH"] == "pbkdf2_sha256$1$c2FsdA==$aGFzaA=="
    assert values["JWT_SECRET"] == "j" * 64
    assert len(values["INTERNAL_API_SECRET"]) == 64


def test_init_without_a_terminal_or_password_says_how(home):
    result = CliRunner().invoke(app, ["init", "--no-service"])

    assert result.exit_code == 1
    assert "Set LONGHOUSE_PASSWORD" in result.output
    assert not (home / "server.env").exists()


def test_serve_reads_the_saved_secrets_and_the_environment_wins(home, monkeypatch):
    server_service.write_server_env({"JWT_SECRET": "saved", "INTERNAL_API_SECRET": "saved-too"})
    monkeypatch.setenv("JWT_SECRET", "exported")
    monkeypatch.delenv("INTERNAL_API_SECRET", raising=False)

    loaded = server_service.load_server_env_into_process()

    assert loaded == ["INTERNAL_API_SECRET"]
    assert os.environ["JWT_SECRET"] == "exported"
    assert os.environ["INTERNAL_API_SECRET"] == "saved-too"
    monkeypatch.delenv("INTERNAL_API_SECRET")


def test_systemd_units_start_serve_at_boot(home, monkeypatch):
    monkeypatch.setattr(server_service, "server_executable", lambda: "/opt/uv tools/bin/longhouse-server")
    args = server_service.serve_arguments("0.0.0.0", 8080, None)

    system = server_service.systemd_unit(args, system=True, home=home.parent)
    user = server_service.systemd_unit(args, system=False, home=home.parent)

    assert 'ExecStart="/opt/uv tools/bin/longhouse-server" serve --host 0.0.0.0 --port 8080' in system
    assert "WantedBy=multi-user.target" in system and f"Environment=HOME={home.parent}" in system
    assert "WantedBy=default.target" in user and "Environment=HOME" not in user
    assert "Restart=on-failure" in user
