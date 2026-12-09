"""Shared helpers for CLI modules."""

from __future__ import annotations

import subprocess
import sys
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from urllib.parse import urlparse
from uuid import UUID

import typer

from zerg.cli.plaintext_guard import enforce_plaintext_rule
from zerg.provider_contract.longhouse_paths import resolve_longhouse_home_from_provider_home
from zerg.services.plaintext_http import HostClass
from zerg.services.plaintext_http import classify_host
from zerg.services.shipper import get_zerg_url
from zerg.services.shipper import load_token


@dataclass(frozen=True)
class ManagedLocalLaunchResponse:
    session_id: str
    provider_session_id: str | None
    attach_command: str
    device_id: str
    run_id: str = ""
    managed_transport: str | None = None
    permission_mode: str = "bypass"
    # Session-scoped hook token for remote_approve launches; the launcher exports
    # it as LONGHOUSE_HOOK_TOKEN so the permission gate authenticates per-session.
    hook_token: str | None = None
    coordination_token: str | None = None


def load_api_credentials(
    *,
    url: str | None,
    token: str | None,
    config_dir: Path | None,
    exit_code: int = 1,
    config_dir_is_provider_home: bool = False,
    resolve_url: Callable[[Path | None], str | None] = get_zerg_url,
    resolve_token: Callable[[Path | None], str | None] = load_token,
) -> tuple[str, str]:
    state_root = resolve_longhouse_home_from_provider_home(config_dir) if config_dir_is_provider_home and config_dir else config_dir
    resolved_url = (url or resolve_url(state_root) or "").strip()
    if not resolved_url:
        typer.secho(f"No Longhouse URL configured. {CONNECT_HINT}", fg=typer.colors.RED)
        raise typer.Exit(code=exit_code)

    resolved_token = (token or resolve_token(state_root) or "").strip()
    if not resolved_token and not tokenless_runtime_url(resolved_url):
        typer.secho(f"No device token found for {resolved_url}. Run 'longhouse auth --url {resolved_url}' first.", fg=typer.colors.RED)
        raise typer.Exit(code=exit_code)

    enforce_plaintext_rule(resolved_url, state_root, exit_code=exit_code)
    return resolved_url, resolved_token


CONNECT_HINT = "Run 'longhouse-server onboard' for a local trial, or 'longhouse auth --url <url>' to connect to a Runtime Host."


def tokenless_runtime_url(url: str) -> bool:
    """A loopback Runtime Host may be asked without a device token.

    The local trial (`longhouse-server onboard`) serves on loopback with auth
    disabled and never mints one, so its own CLI reads it tokenless. A loopback
    server that does require sign-in answers 401, and the command says so.
    """
    try:
        host = urlparse(url).hostname or ""
    except ValueError:
        return False
    return classify_host(host) is HostClass.LOOPBACK


def parse_uuid_or_exit(
    raw: str | None,
    *,
    label: str,
    missing_message: str | None = None,
) -> str:
    value = str(raw or "").strip()
    if not value:
        typer.secho(missing_message or f"{label} is required.", fg=typer.colors.RED)
        raise typer.Exit(code=1)

    try:
        return str(UUID(value))
    except ValueError:
        typer.secho(f"{label} must be a valid UUID.", fg=typer.colors.RED)
        raise typer.Exit(code=1) from None


def git_output(cwd: Path, *args: str) -> str | None:
    completed = subprocess.run(
        ["git", "-C", str(cwd), *args],
        check=False,
        capture_output=True,
        text=True,
    )
    if completed.returncode != 0:
        return None
    value = completed.stdout.strip()
    return value or None


def interactive_stdio() -> bool:
    return sys.stdin.isatty() and sys.stdout.isatty()
