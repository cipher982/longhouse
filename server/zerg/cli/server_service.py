"""A self-hosted Runtime Host that survives a reboot: saved secrets and a boot service.

`longhouse-server serve` on a public address needs three secrets
(LONGHOUSE_PASSWORD_HASH, JWT_SECRET, INTERNAL_API_SECRET). Kept only in a
shell, they were gone after a reboot, and nothing started the server anyway.
`longhouse-server init` writes them to ~/.longhouse/server.env (0600), which
`serve` reads on every start, and installs a service that starts `serve` at
boot: a systemd system unit when run as root, a systemd user unit otherwise
(it starts at boot once lingering is on), a launchd agent on macOS.
"""

from __future__ import annotations

import base64
import hashlib
import os
import plistlib
import secrets
import shutil
import subprocess
import sys
from dataclasses import dataclass
from pathlib import Path

from zerg.provider_contract.longhouse_paths import resolve_longhouse_home

SERVER_ENV_FILENAME = "server.env"
SECRET_KEYS = ("LONGHOUSE_PASSWORD_HASH", "JWT_SECRET", "INTERNAL_API_SECRET")
UNIT_NAME = "longhouse-server.service"
LAUNCHD_LABEL = "ai.longhouse.server"


def server_env_path() -> Path:
    return resolve_longhouse_home() / SERVER_ENV_FILENAME


def read_server_env(path: Path | None = None) -> dict[str, str]:
    """KEY=VALUE lines; blank lines and # comments are ignored."""
    path = path or server_env_path()
    values: dict[str, str] = {}
    try:
        text = path.read_text(encoding="utf-8")
    except FileNotFoundError:
        return values
    for line in text.splitlines():
        line = line.strip()
        if not line or line.startswith("#") or "=" not in line:
            continue
        key, _, value = line.partition("=")
        values[key.strip()] = value.strip().strip("'\"")
    return values


def write_server_env(values: dict[str, str], path: Path | None = None) -> Path:
    """Write the file readable only by its owner, replacing it atomically."""
    path = path or server_env_path()
    path.parent.mkdir(parents=True, exist_ok=True)
    temp = path.with_name(f".{path.name}.tmp")
    body = "# Written by `longhouse-server init`; `longhouse-server serve` reads it on every start.\n"
    body += "".join(f"{key}={value}\n" for key, value in values.items())
    descriptor = os.open(str(temp), os.O_WRONLY | os.O_CREAT | os.O_TRUNC, 0o600)
    try:
        os.write(descriptor, body.encode("utf-8"))
    finally:
        os.close(descriptor)
    os.chmod(temp, 0o600)
    os.replace(temp, path)
    return path


def load_server_env_into_process(path: Path | None = None) -> list[str]:
    """Fill missing environment variables from server.env; explicit environment wins."""
    loaded = []
    for key, value in read_server_env(path).items():
        if key not in os.environ:
            os.environ[key] = value
            loaded.append(key)
    return loaded


def hash_password(password: str) -> str:
    iterations = 600_000
    salt = secrets.token_bytes(16)
    derived = hashlib.pbkdf2_hmac("sha256", password.encode("utf-8"), salt, iterations)
    return "pbkdf2_sha256${}${}${}".format(
        iterations,
        base64.b64encode(salt).decode("ascii"),
        base64.b64encode(derived).decode("ascii"),
    )


def ensure_secrets(password: str | None, *, reset_password: bool = False) -> tuple[dict[str, str], list[str]]:
    """Existing values stay; a value already exported in this shell is adopted; the rest is created.

    Returns the saved values and the keys that changed. `password` is needed
    only when there is no hash yet (or `reset_password`).
    """
    values = read_server_env()
    changed: list[str] = []
    for key in SECRET_KEYS:
        if key in values and not (key == "LONGHOUSE_PASSWORD_HASH" and reset_password):
            continue
        exported = os.environ.get(key, "").strip()
        if key == "LONGHOUSE_PASSWORD_HASH":
            if password:
                values[key] = hash_password(password)
            elif exported and not reset_password:
                values[key] = exported
            else:
                raise ValueError("a password is needed to create LONGHOUSE_PASSWORD_HASH")
        else:
            values[key] = exported or secrets.token_hex(32)
        changed.append(key)
    if changed:
        write_server_env(values)
    return values, changed


@dataclass(frozen=True)
class ServicePlan:
    kind: str  # "systemd-system", "systemd-user", "launchd", or "none"
    path: Path | None
    text: str
    start_commands: tuple[tuple[str, ...], ...]
    note: str | None = None


def server_executable() -> str:
    found = shutil.which("longhouse-server")
    if found:
        return str(Path(found).resolve())
    return str(Path(sys.argv[0]).resolve())


def serve_arguments(host: str, port: int, domain: str | None) -> list[str]:
    args = [server_executable(), "serve", "--host", host, "--port", str(port)]
    if domain:
        args += ["--domain", domain]
    return args


def _has_systemd() -> bool:
    return sys.platform.startswith("linux") and Path("/run/systemd/system").is_dir()


def _linger_enabled(user: str) -> bool:
    return Path("/var/lib/systemd/linger", user).exists()


def systemd_unit(args: list[str], *, system: bool, home: Path) -> str:
    quoted = " ".join(_systemd_quote(arg) for arg in args)
    environment = [f"Environment=HOME={_systemd_quote(str(home))}"] if system else []
    if os.environ.get("LONGHOUSE_HOME"):
        environment.append(f"Environment=LONGHOUSE_HOME={_systemd_quote(os.environ['LONGHOUSE_HOME'])}")
    lines = [
        "[Unit]",
        "Description=Longhouse Runtime Host",
        "After=network-online.target",
        "Wants=network-online.target",
        "",
        "[Service]",
        f"ExecStart={quoted}",
        *environment,
        "Restart=on-failure",
        "RestartSec=5",
        "",
        "[Install]",
        f"WantedBy={'multi-user.target' if system else 'default.target'}",
        "",
    ]
    return "\n".join(lines)


def _systemd_quote(value: str) -> str:
    if value and all(ch.isalnum() or ch in "/._-:=+@," for ch in value):
        return value
    return '"' + value.replace("\\", "\\\\").replace('"', '\\"') + '"'


def plan_service(host: str, port: int, domain: str | None) -> ServicePlan:
    args = serve_arguments(host, port, domain)
    home = Path.home()
    if sys.platform == "darwin":
        path = home / "Library" / "LaunchAgents" / f"{LAUNCHD_LABEL}.plist"
        log = str(resolve_longhouse_home() / "server.log")
        text = plistlib.dumps(
            {
                "Label": LAUNCHD_LABEL,
                "ProgramArguments": args,
                "RunAtLoad": True,
                "KeepAlive": True,
                "StandardOutPath": log,
                "StandardErrorPath": log,
            }
        ).decode("utf-8")
        domain_target = f"gui/{os.getuid()}"
        return ServicePlan(
            "launchd",
            path,
            text,
            (("launchctl", "bootout", f"{domain_target}/{LAUNCHD_LABEL}"), ("launchctl", "bootstrap", domain_target, str(path))),
        )
    if not _has_systemd():
        return ServicePlan(
            "none",
            None,
            "",
            (),
            note="This machine has no systemd, so nothing can start Longhouse at boot. "
            f"Start it yourself after each boot: longhouse-server {' '.join(args[1:])} --daemon",
        )
    if os.geteuid() == 0:
        path = Path("/etc/systemd/system") / UNIT_NAME
        return ServicePlan(
            "systemd-system",
            path,
            systemd_unit(args, system=True, home=home),
            (("systemctl", "daemon-reload"), ("systemctl", "enable", "--now", UNIT_NAME), ("systemctl", "restart", UNIT_NAME)),
        )
    user = os.environ.get("USER") or Path.home().name
    path = home / ".config" / "systemd" / "user" / UNIT_NAME
    note = None
    if not _linger_enabled(user):
        note = (
            f"A user service starts when {user} logs in. To start it at boot without a login, run once: sudo loginctl enable-linger {user}"
        )
    return ServicePlan(
        "systemd-user",
        path,
        systemd_unit(args, system=False, home=home),
        (
            ("systemctl", "--user", "daemon-reload"),
            ("systemctl", "--user", "enable", "--now", UNIT_NAME),
            ("systemctl", "--user", "restart", UNIT_NAME),
        ),
        note=note,
    )


def install_service(plan: ServicePlan) -> list[str]:
    """Write the unit and start it. Returns the failures (empty when it started)."""
    if plan.path is None:
        return []
    plan.path.parent.mkdir(parents=True, exist_ok=True)
    plan.path.write_text(plan.text, encoding="utf-8")
    failures = []
    for index, command in enumerate(plan.start_commands):
        result = subprocess.run(list(command), capture_output=True, text=True, check=False)
        # launchctl bootout of a service that is not loaded yet fails; that is expected.
        if result.returncode != 0 and not (plan.kind == "launchd" and index == 0):
            failures.append(f"{' '.join(command)}: {(result.stderr or result.stdout).strip() or f'exit {result.returncode}'}")
    return failures


def installed_service() -> ServicePlan | None:
    """The service `init` installed on this machine, if any (used to restart after an upgrade)."""
    home = Path.home()
    candidates = [
        ("launchd", home / "Library" / "LaunchAgents" / f"{LAUNCHD_LABEL}.plist"),
        ("systemd-system", Path("/etc/systemd/system") / UNIT_NAME),
        ("systemd-user", home / ".config" / "systemd" / "user" / UNIT_NAME),
    ]
    for kind, path in candidates:
        if not path.exists():
            continue
        if kind == "launchd":
            target = f"gui/{os.getuid()}/{LAUNCHD_LABEL}"
            return ServicePlan(kind, path, "", (("launchctl", "kickstart", "-k", target),))
        if kind == "systemd-system":
            if os.geteuid() != 0:
                continue
            return ServicePlan(kind, path, "", (("systemctl", "restart", UNIT_NAME),))
        return ServicePlan(kind, path, "", (("systemctl", "--user", "restart", UNIT_NAME),))
    return None
