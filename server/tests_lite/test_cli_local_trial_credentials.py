"""After `longhouse-server onboard --topology local`, the README's next commands must just work.

The trial serves on loopback with auth disabled and mints no device token, so
`recall`, `tail` and `sessions list` stopped at "No device token found".
"""

from __future__ import annotations

import pytest
import typer

from zerg.cli._common import load_api_credentials
from zerg.cli._common import tokenless_runtime_url


@pytest.mark.parametrize("url", ["http://127.0.0.1:8080", "http://localhost:8080/", "http://[::1]:8080"])
def test_a_loopback_runtime_host_is_read_without_a_device_token(url):
    assert tokenless_runtime_url(url)
    resolved_url, token = load_api_credentials(
        url=None, token=None, config_dir=None, resolve_url=lambda _root: url, resolve_token=lambda _root: None
    )
    assert (resolved_url, token) == (url, "")


@pytest.mark.parametrize("url", ["https://me.longhouse.ai", "http://100.64.0.1:8080", "http://192.168.1.20:8080"])
def test_any_other_runtime_host_still_needs_one(url, capsys):
    assert not tokenless_runtime_url(url)
    with pytest.raises(typer.Exit):
        load_api_credentials(url=url, token=None, config_dir=None, resolve_url=lambda _root: None, resolve_token=lambda _root: None)
    assert f"longhouse auth --url {url}" in capsys.readouterr().out


def test_no_url_names_the_local_trial(capsys):
    with pytest.raises(typer.Exit):
        load_api_credentials(url=None, token=None, config_dir=None, resolve_url=lambda _root: None, resolve_token=lambda _root: None)
    assert "longhouse-server onboard" in capsys.readouterr().out
