"""Serve command for starting the Longhouse server.

Commands:
- serve: Start the Longhouse server with uvicorn
- serve --daemon: Start as background daemon
- serve --stop: Stop running daemon
- status: Show local Longhouse health (one-line summary or --verbose detail)
"""

from __future__ import annotations

import base64
import ipaddress
import os
import secrets
import signal
import socket
import sys
import time
from pathlib import Path
from typing import NoReturn
from typing import Optional
from urllib.parse import urlparse

import typer

from zerg.provider_contract.longhouse_paths import resolve_longhouse_home
from zerg.services.plaintext_http import OPT_IN_FLAG
from zerg.services.plaintext_http import HostClass
from zerg.services.plaintext_http import classify_host
from zerg.services.shipper.token import normalize_zerg_url

# Longer than any client or proxy keeps an idle upstream connection (Go's
# transport and Caddy keep theirs up to two minutes).
HTTP_KEEP_ALIVE_SECONDS = 130

app = typer.Typer(help="Longhouse server commands")


def _get_lan_ip() -> str | None:
    """Return the LAN IP the OS would use for outbound traffic.

    Uses a UDP connect (no packets sent) to query the routing table.
    Returns None if the machine is offline or only has loopback.
    """
    try:
        s = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        s.connect(("8.8.8.8", 80))
        ip = s.getsockname()[0]
        s.close()
        ip_obj = ipaddress.ip_address(ip)
        if ip_obj.is_loopback or ip_obj.is_link_local:
            return None
        return ip
    except OSError:
        return None


def _get_tailscale_ip() -> str | None:
    """This machine's Tailscale IPv4 address, if it is on a tailnet."""
    try:
        import psutil

        for addresses in psutil.net_if_addrs().values():
            for address in addresses:
                if address.family == socket.AF_INET and classify_host(address.address) is HostClass.TAILSCALE:
                    return address.address
    except Exception:
        pass
    return None


def _host_is_public(host: str) -> bool:
    """Return True when binding ``host`` exposes the server beyond this machine.

    Wildcard binds ("", 0.0.0.0, ::) are public. A concrete address is public
    when it is not a loopback address. ``localhost`` is the only hostname we
    treat as local; any other hostname is assumed routable (fail safe).
    """
    if host in ("", "0.0.0.0", "::"):
        return True
    if host == "localhost":
        return False
    try:
        return not ipaddress.ip_address(host).is_loopback
    except ValueError:
        # Not an IP literal and not "localhost" → assume routable hostname.
        return True


def warn_plain_http_bind(host: str, public_url: str | None) -> None:
    """Warn when the server is reachable off this machine without https in front.

    Browser logins work over plain http (cookies are not ``Secure`` there), but the
    password and session cookie then cross the network in the clear, except over
    Tailscale, which WireGuard encrypts. Native clients follow the shared rule
    (``zerg.services.plaintext_http``): http to a Tailscale address or loopback is
    accepted, http to a LAN address needs an explicit opt-in, anything else needs https.
    """
    if public_url and public_url.startswith("https://"):
        # TLS is declared in front of this port. Cookies are Secure only for requests the
        # server sees arriving over https, which behind a proxy on another machine or
        # container takes FORWARDED_ALLOW_IPS (uvicorn trusts X-Forwarded-Proto from loopback only).
        if _host_is_public(host):
            typer.secho(
                "  Cookies are Secure only for requests that arrive over https: a TLS proxy on another machine "
                "or container must be listed in FORWARDED_ALLOW_IPS (or set LONGHOUSE_COOKIE_SECURE=1 "
                "when every request is https).",
                fg=typer.colors.YELLOW,
            )
            typer.echo("")
        return
    if not (_host_is_public(host) or (public_url and normalize_zerg_url(public_url) is None)):
        return
    typer.secho(
        "  WARNING: plain http off this machine sends the password and session cookie unencrypted: "
        "fine over Tailscale/WireGuard or a trusted LAN, otherwise put https in front "
        "(Caddy, nginx, or `tailscale serve`).",
        fg=typer.colors.YELLOW,
    )
    typer.secho(
        "  Native clients (`longhouse auth`, the Machine Agent, the apps) accept http:// to a Tailscale address "
        f"(100.x or *.ts.net) with no flag. A plain LAN address needs {OPT_IN_FLAG}; anything else needs https.",
        fg=typer.colors.YELLOW,
    )
    typer.echo("")


def _effective_auth_disabled() -> bool:
    """Return True when runtime auth will be OFF, mirroring config resolution.

    Delegates to the SAME resolution the runtime uses so the gate can't drift:
    auth is disabled when AUTH_DISABLED/DEMO_MODE/TESTING is truthy OR when
    APP_MODE resolves to demo (APP_MODE=dev alone does NOT disable auth in
    config). Read after the repo .env is loaded so file-based config cannot
    slip past the gate.
    """

    def _truthy(value: str | None) -> bool:
        return bool(value) and value.strip().lower() in {"1", "true", "yes", "on"}

    if _truthy(os.environ.get("AUTH_DISABLED")) or _truthy(os.environ.get("DEMO_MODE")) or _truthy(os.environ.get("TESTING")):
        return True
    # Mirror config exactly: demo_mode (which now includes APP_MODE=demo) also
    # disables auth. Catch it here so `APP_MODE=demo serve --host 0.0.0.0`
    # cannot slip past the public-bind gate. (APP_MODE=dev alone does NOT
    # disable auth in config, so it is intentionally not treated as such here.)
    try:
        from zerg.config import AppMode
        from zerg.config import resolve_app_mode

        return resolve_app_mode() is AppMode.DEMO
    except Exception:
        return False


def _load_repo_env_for_gate() -> None:
    """Load the repo-root .env so the public-bind gate sees runtime auth config.

    Mirrors config._load_settings(): .env supplies defaults while explicit
    process configuration wins. Without this, an AUTH_DISABLED=1 / DEMO_MODE=1
    present only in .env would bypass the gate (the gate runs before app config loads).
    Skipped under TESTING so unit tests are not polluted by a real .env.
    """
    if os.getenv("TESTING", "").strip().lower() in {"1", "true", "yes", "on"}:
        return
    try:
        from dotenv import load_dotenv

        from zerg.config import _REPO_ROOT  # safe: config import does not load the DB

        env_path = _REPO_ROOT / ".env"
        if env_path.exists():
            load_dotenv(env_path, override=False)
    except Exception:
        # Never let env discovery crash startup; the gate then sees process env only.
        pass


def _apply_runtime_public_url(public_url: str | None, *, force: bool = False) -> str | None:
    """Seed runtime env vars from the CLI/public config when needed."""
    configured = os.getenv("APP_PUBLIC_URL") or os.getenv("PUBLIC_SITE_URL")
    effective = public_url if force else (configured or public_url)
    if not effective:
        return None

    if force or not os.getenv("APP_PUBLIC_URL"):
        os.environ["APP_PUBLIC_URL"] = effective
    if force or not os.getenv("PUBLIC_SITE_URL"):
        os.environ["PUBLIC_SITE_URL"] = effective

    return effective


def _get_longhouse_home() -> Path:
    """Return the Longhouse home directory (~/.longhouse), creating if needed."""
    longhouse_home = resolve_longhouse_home()
    longhouse_home.mkdir(parents=True, exist_ok=True)
    return longhouse_home


def _get_default_db_path() -> Path:
    """Return the default SQLite database path."""
    return _get_longhouse_home() / "longhouse.db"


def _get_or_create_fernet_secret() -> str:
    """Get or create a persistent FERNET_SECRET for lite mode.

    Stores the secret in ~/.longhouse/fernet.key for persistence across restarts.
    Uses secure file creation to avoid permission race conditions.
    """
    secret_file = _get_longhouse_home() / "fernet.key"

    if secret_file.exists():
        return secret_file.read_text().strip()

    # Generate a new Fernet-compatible key (32 bytes, URL-safe base64)
    key = base64.urlsafe_b64encode(secrets.token_bytes(32)).decode()

    # Secure file creation: open with O_CREAT|O_EXCL and 0600 permissions
    # This avoids the race condition of write-then-chmod
    fd = os.open(str(secret_file), os.O_WRONLY | os.O_CREAT | os.O_EXCL, 0o600)
    try:
        os.write(fd, key.encode())
    finally:
        os.close(fd)

    return key


def _mask_db_url(url: str) -> str:
    """Mask sensitive parts of a database URL for display."""
    if not url or url.startswith("sqlite"):
        return url

    try:
        parsed = urlparse(url)
        if parsed.password:
            # Mask password in URL
            masked = url.replace(f":{parsed.password}@", ":****@")
            return masked
        return url
    except Exception:
        # If parsing fails, just show the host part if @ is present
        if "@" in url:
            return f"...@{url.split('@')[-1]}"
        return url


def _apply_lite_mode_defaults(*, public_intent: bool = False) -> None:
    """Apply default environment variables for lite (SQLite) mode.

    Sets up sensible defaults for zero-config OSS startup:
    - SQLite database in ~/.longhouse/longhouse.db
    - Auth disabled (single-user local install) ONLY on a loopback bind
    - Single-tenant mode
    - Auto-generated FERNET_SECRET

    ``public_intent`` is True when the operator asked to bind beyond loopback
    (``--host 0.0.0.0``/``::`` or ``--domain``). In that case we do NOT silently
    default ``AUTH_DISABLED=1`` — an unauthenticated server must never be the
    default on a public interface. The caller enforces the explicit gate.
    """
    # Database URL
    if not os.environ.get("DATABASE_URL"):
        default_db = _get_default_db_path()
        os.environ["DATABASE_URL"] = f"sqlite:///{default_db}"

    # Auth disabled for local use only. On a public bind we leave AUTH_DISABLED
    # unset so auth is enabled by default; the operator must opt in explicitly.
    if "AUTH_DISABLED" not in os.environ and not public_intent:
        os.environ["AUTH_DISABLED"] = "1"

    # Single-tenant mode
    if "SINGLE_TENANT" not in os.environ:
        os.environ["SINGLE_TENANT"] = "1"

    # FERNET_SECRET (required by crypto module)
    if not os.environ.get("FERNET_SECRET"):
        os.environ["FERNET_SECRET"] = _get_or_create_fernet_secret()


def _port_is_free(host: str, port: int) -> bool:
    """True when nothing listens on host:port.

    The probe sets SO_REUSEADDR like uvicorn does on its own listener. Without it a
    server that stopped seconds ago leaves TIME_WAIT sockets on the port for about a
    minute and the probe says "already in use" for a port that `lsof` shows empty:
    `serve --stop` followed by `serve` (the README's own trial-to-self-host step)
    failed that way.
    """
    probe_host = "127.0.0.1" if host in ("0.0.0.0", "::", "") else host

    # A listener answers a connect on every platform. SO_REUSEADDR alone is not enough to
    # see one: BSD/macOS let a second reuseaddr socket bind beside a wildcard or specific
    # listener that Linux would refuse.
    family = socket.AF_INET6 if ":" in probe_host else socket.AF_INET
    probe = socket.socket(family, socket.SOCK_STREAM)
    try:
        probe.settimeout(0.5)
        if probe.connect_ex((probe_host, port)) == 0:
            return False
    except OSError:
        pass  # an address the probe cannot resolve: the bind below decides, as it always did
    finally:
        probe.close()

    sock = socket.socket(family, socket.SOCK_STREAM)
    try:
        sock.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
        sock.bind((probe_host, port))
        return True
    except OSError:
        return False
    finally:
        sock.close()


def _print_public_auth_setup() -> None:
    """How to give a public bind its password and secrets, and the proxy escape hatch."""
    typer.echo("  Set a password and save the secrets (once; they survive restarts and reboots):")
    typer.secho("    longhouse-server init --host 0.0.0.0", fg=typer.colors.BRIGHT_BLACK)
    typer.echo("  It also starts Longhouse at boot. Without a service: longhouse-server init --no-service")
    typer.echo("")
    typer.echo("  Or, if a trusted reverse proxy already authenticates requests,")
    typer.echo("  re-run with --allow-public-no-auth to accept the risk.")


def _exit_on_invalid_config(error: RuntimeError, *, public_intent: bool) -> NoReturn:
    """Turn a settings-validation failure into a readable exit instead of a traceback.

    Importing `zerg.main` validates the environment. On a public bind with auth on and
    nothing configured, that raised a 30-line rich traceback ending in a message that
    asked for Google OAuth credentials and never named the password variable the
    README tells the operator to set.
    """
    typer.secho("ERROR: Longhouse cannot start with this configuration.", fg=typer.colors.RED)
    typer.echo("")
    for line in str(error).splitlines():
        if line.strip() and not line.startswith(("Set these", "Deployment will fail", "Current DATABASE_URL", "LLM available")):
            typer.echo(f"  {line}")
    typer.echo("")
    if public_intent:
        _print_public_auth_setup()
    raise typer.Exit(code=1)


def _get_pid_file() -> Path:
    """Get the path to the server PID file."""
    return _get_longhouse_home() / "server.pid"


def _get_log_file() -> Path:
    """Get the path to the server log file."""
    return _get_longhouse_home() / "server.log"


def _is_server_running() -> tuple[bool, int | None]:
    """Check if server is already running.

    Returns:
        Tuple of (is_running, pid)
    """
    pid_file = _get_pid_file()
    if not pid_file.exists():
        return False, None

    try:
        pid = int(pid_file.read_text().strip())
    except (ValueError, OSError):
        # Empty or half-written: a daemon is mid-startup. Not proof of anything, and not ours to delete.
        return False, None
    try:
        # Check if process exists
        os.kill(pid, 0)
        return True, pid
    except PermissionError:
        return True, pid  # exists, owned by someone else
    except OSError:
        # PID file exists but process is gone
        pid_file.unlink(missing_ok=True)
        return False, None


# The first start after `uv tool install` compiles every Python module it imports, which took
# about 50 seconds on a fresh Ubuntu container; later starts take a few seconds.
DAEMON_START_TIMEOUT_SECONDS = 120.0
# Shutdown drains catalogd, searchd and the worker pools, which can outlast a few seconds.
STOP_TIMEOUT_SECONDS = 30.0


def _await_daemon_ready(host: str, port: int, *, timeout: float = DAEMON_START_TIMEOUT_SECONDS) -> tuple[bool, str]:
    """Wait for a just-forked daemon to answer, or to be seen dead.

    The daemon detaches before it imports the app, so a startup failure (a bad
    environment, an owner mismatch in the database) used to leave the parent printing
    "Starting daemon..." and exiting 0 while the server was already gone; the only
    trace was in the log.
    """
    import urllib.error
    import urllib.request

    probe_host = "127.0.0.1" if host in ("0.0.0.0", "::", "") else host
    url = f"http://{probe_host}:{port}/api/health" if ":" not in probe_host else f"http://[{probe_host}]:{port}/api/health"
    # Loopback must not go through http_proxy/ALL_PROXY: a proxy with no loopback no_proxy entry
    # would report a healthy daemon as not answering.
    opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        try:
            opener.open(url, timeout=1).close()
            return True, ""
        except urllib.error.HTTPError:
            return True, ""  # answering, whatever it says about its own health
        except OSError:
            pass
        pid_file = _get_pid_file()
        if pid_file.exists():
            try:
                os.kill(int(pid_file.read_text().strip()), 0)
            except ProcessLookupError:
                return False, "the server process exited during startup"
            except (ValueError, OSError):
                pass  # empty or half-written pid file, or not ours to signal: still coming up
        time.sleep(0.4)
    return False, f"the server did not answer on port {port} within {int(timeout)}s"


def _log_tail(lines: int = 12) -> str:
    try:
        text = _get_log_file().read_text(errors="replace")
    except OSError:
        return ""
    return "\n".join(text.splitlines()[-lines:])


def _daemonize(*, host: str, port: int) -> None:
    """Fork into background daemon process (Unix only).

    The parent waits for the daemon to answer before it exits, and exits 1 with the
    log tail when it does not.
    """
    # First fork
    try:
        pid = os.fork()
        if pid > 0:
            # Parent: report whether the daemon came up, then exit
            ready, detail = _await_daemon_ready(host, port)
            if ready:
                sys.exit(0)
            typer.secho(f"ERROR: The server did not start: {detail}.", fg=typer.colors.RED)
            tail = _log_tail()
            if tail:
                typer.echo(f"  Last lines of {_get_log_file()}:")
                for line in tail.splitlines():
                    typer.echo(f"    {line}")
            sys.exit(1)
    except OSError as e:
        raise RuntimeError(f"First fork failed: {e}") from e

    # Decouple from parent environment
    os.chdir("/")
    os.setsid()
    # Use restrictive umask for security (owner read/write only)
    os.umask(0o077)

    # Second fork
    try:
        pid = os.fork()
        if pid > 0:
            # Parent exits
            sys.exit(0)
    except OSError as e:
        raise RuntimeError(f"Second fork failed: {e}") from e

    # Redirect standard file descriptors
    sys.stdout.flush()
    sys.stderr.flush()

    log_file = _get_log_file()
    with open("/dev/null") as devnull:
        os.dup2(devnull.fileno(), sys.stdin.fileno())

    # Open log file with secure permissions (0600)
    log_fd = os.open(str(log_file), os.O_WRONLY | os.O_CREAT | os.O_APPEND, 0o600)
    os.dup2(log_fd, sys.stdout.fileno())
    os.dup2(log_fd, sys.stderr.fileno())
    os.close(log_fd)

    # Write PID file
    pid_file = _get_pid_file()
    pid_file.write_text(str(os.getpid()))
    pid_file.chmod(0o600)


def _build_demo_db(db_path: Path) -> None:
    """Build the same storage-v2 corpus used by the marketing harness."""
    from zerg.services.demo_database import build_demo_database

    build_demo_database(db_path)


def _demo_mode_requested() -> bool:
    """DEMO_MODE / APP_MODE=demo, resolved the way runtime config does."""
    from zerg.config import AppMode
    from zerg.config import resolve_app_mode

    if os.environ.get("DEMO_MODE", "").strip().lower() in {"1", "true", "yes", "on"}:
        return True
    return resolve_app_mode() is AppMode.DEMO


def _ensure_demo_corpus(database_url: str) -> None:
    """Give a demo-mode runtime its sample sessions on first start.

    The public demo runs `serve` with DEMO_MODE=1 on a fresh container, so
    without this it served an empty timeline. An existing database is never
    touched: the corpus is built only where no database file exists yet.
    """
    from zerg.config import sqlite_file_path

    db_path = sqlite_file_path(database_url)
    if db_path is None or db_path.exists():
        return
    typer.echo(f"Demo mode: building sample data at {db_path}...")
    _build_demo_db(db_path)


def _ensure_runtime_daemons() -> None:
    """Fetch catalogd and searchd before the server needs them.

    The wheel is pure Python; an installed release fetches the two Rust daemons from the GitHub release of its
    own version (signed checksums, like the engine). A source checkout or the container already has them.
    """
    from zerg.services.runtime_artifacts import CANONICAL_BINARY_NAMES
    from zerg.services.runtime_artifacts import RUNTIME_DAEMON_BIN_ENV_VARS
    from zerg.services.runtime_artifacts import RUNTIME_DAEMONS
    from zerg.services.runtime_artifacts import ensure_runtime_daemon
    from zerg.services.runtime_artifacts import locate_runtime_daemon

    for component in RUNTIME_DAEMONS:
        if locate_runtime_daemon(component) is not None:
            continue
        name = CANONICAL_BINARY_NAMES[component]
        typer.echo(f"Fetching {name} for this Longhouse version...")
        try:
            path = ensure_runtime_daemon(component)
        except Exception as error:
            typer.secho(f"ERROR: Could not install {name}: {error}", fg=typer.colors.RED)
            typer.echo("  From source: make build-runtime-host")
            typer.echo(f"  Or point {RUNTIME_DAEMON_BIN_ENV_VARS[component]} at a built {name}.")
            raise typer.Exit(code=1) from None
        typer.echo(f"  {name}: {path}")


@app.command()
def serve(
    host: str = typer.Option(
        "127.0.0.1",
        "--host",
        help="Host to bind to",
    ),
    port: int = typer.Option(
        8080,
        "--port",
        "-p",
        help="Port to bind to",
    ),
    reload: bool = typer.Option(
        False,
        "--reload",
        "-r",
        help="Enable auto-reload (dev mode)",
    ),
    db: Optional[str] = typer.Option(
        None,
        "--db",
        "-d",
        help="Database URL (default: sqlite:///~/.longhouse/longhouse.db)",
    ),
    workers: int = typer.Option(
        1,
        "--workers",
        "-w",
        help="Number of worker processes",
    ),
    daemon: bool = typer.Option(
        False,
        "--daemon",
        help="Run as background daemon",
    ),
    stop: bool = typer.Option(
        False,
        "--stop",
        help="Stop running daemon",
    ),
    demo: bool = typer.Option(
        False,
        "--demo",
        help="Use demo database with sample data",
    ),
    demo_fresh: bool = typer.Option(
        False,
        "--demo-fresh",
        help="Rebuild demo database with sample data (implies --demo)",
    ),
    domain: Optional[str] = typer.Option(
        None,
        "--domain",
        help="Public domain (e.g. longhouse.example.com). Stored in config, shown at startup.",
    ),
    allow_public_no_auth: bool = typer.Option(
        False,
        "--allow-public-no-auth",
        help="Allow binding to a public interface with auth disabled (e.g. behind a trusted reverse proxy that authenticates). Dangerous; off by default.",
    ),
) -> None:
    """Start the Longhouse server.

    Uses SQLite for zero-config startup. On a loopback bind auth is disabled
    for frictionless local use; on a public bind (``--host 0.0.0.0``/``::`` or
    ``--domain``) auth is REQUIRED unless you pass ``--allow-public-no-auth``.

    Examples:
        longhouse-server serve                                     # SQLite on localhost:8080
        longhouse-server serve --demo                              # Start with sample data
        longhouse-server serve --demo-fresh                        # Rebuild demo data on start
        longhouse-server serve --daemon                            # Run in background
        longhouse-server serve --stop                              # Stop background server
        longhouse-server serve --host 0.0.0.0 --port 80            # Public bind (auth required)
        longhouse-server serve --host 0.0.0.0 --domain my.host.com # LAN + public domain
        longhouse-server serve --reload                            # Dev mode with auto-reload
    """
    from zerg.cli.runtime_server import run_runtime_server
    from zerg.utils.process_name import set_process_name

    set_process_name("lh-serve")

    # Handle --stop flag
    if stop:
        is_running, pid = _is_server_running()
        if not is_running:
            typer.echo("Server is not running")
            return

        try:
            os.kill(pid, signal.SIGTERM)
            deadline = time.monotonic() + STOP_TIMEOUT_SECONDS
            while time.monotonic() < deadline:
                try:
                    os.kill(pid, 0)
                except ProcessLookupError:
                    break
                time.sleep(0.1)
            else:
                typer.secho(
                    f"Timed out waiting for server process {pid} to exit",
                    fg=typer.colors.RED,
                )
                raise typer.Exit(code=1)
            typer.secho(f"Stopped server (PID {pid})", fg=typer.colors.GREEN)
            _get_pid_file().unlink(missing_ok=True)
        except OSError as e:
            typer.secho(f"Failed to stop server: {e}", fg=typer.colors.RED)
            raise typer.Exit(code=1) from None
        return

    # Check if already running when starting daemon
    if daemon:
        is_running, existing_pid = _is_server_running()
        if is_running:
            typer.secho(
                f"Server already running (PID {existing_pid})",
                fg=typer.colors.YELLOW,
            )
            typer.echo("Use 'longhouse-server serve --stop' to stop it first")
            raise typer.Exit(code=1)

    # Load the repo .env first so the gate evaluates the SAME auth inputs the
    # runtime will (file-based AUTH_DISABLED/DEMO_MODE must not slip past).
    _load_repo_env_for_gate()
    # The secrets `longhouse-server init` saved, so a restart or a reboot needs no shell exports.
    if os.getenv("TESTING", "").strip().lower() not in {"1", "true", "yes", "on"}:
        from zerg.cli.server_service import load_server_env_into_process

        load_server_env_into_process()

    # Determine public intent before applying defaults: any non-loopback host or
    # a configured public domain means the server is reachable beyond this machine.
    public_intent = _host_is_public(host) or bool(domain)

    # Apply lite mode defaults early (before any imports that trigger config loading).
    # On a public bind we do NOT auto-disable auth.
    _apply_lite_mode_defaults(public_intent=public_intent)

    # Handle demo mode (may override DATABASE_URL set above)
    if demo or demo_fresh:
        demo_db_path = _get_longhouse_home() / "demo.db"
        if demo_fresh and demo_db_path.exists():
            demo_db_path.unlink()

        # Set DATABASE_URL before _build_demo_db so that any module-level
        # engine initialisation triggered by the import chain picks up the
        # demo database, not the default longhouse.db.
        os.environ["DATABASE_URL"] = f"sqlite:///{demo_db_path}"

        if not demo_db_path.exists():
            typer.echo("Building demo database with sample data...")
            _build_demo_db(demo_db_path)
        # Sample data, not DEMO_MODE (which also disables auth): this only
        # lists the whole corpus as it ages, as the public demo does.
        os.environ["LONGHOUSE_DEMO_CORPUS"] = "1"
        typer.secho("Demo mode: using sample data", fg=typer.colors.CYAN)
        typer.echo("")
    elif db:
        # Set database URL if explicitly provided
        os.environ["DATABASE_URL"] = db

    if not (demo or demo_fresh) and _demo_mode_requested():
        _ensure_demo_corpus(os.environ["DATABASE_URL"])

    db_url = os.environ["DATABASE_URL"]
    is_sqlite = db_url.startswith("sqlite")

    # Safety gate: never expose an unauthenticated server on a public interface.
    # Evaluate the full set of auth-disabling inputs (AUTH_DISABLED/DEMO_MODE/
    # TESTING), matching how runtime config resolves auth_disabled.
    auth_disabled = _effective_auth_disabled()

    # Coerce to a real bool: direct (non-Typer) callers may pass the Typer
    # OptionInfo sentinel, which is truthy and would silently open the gate.
    allow_public_no_auth = allow_public_no_auth is True

    # Env-var equivalent of --allow-public-no-auth, for container/managed deploys
    # (e.g. the hosted demo runtime) where the start command is fixed in the
    # image and the public-no-auth decision is made by the operator's env. A
    # self-hoster who doesn't set this still gets the hard refusal below.
    if os.environ.get("LONGHOUSE_ALLOW_PUBLIC_NO_AUTH", "").strip().lower() in ("1", "true", "yes", "on"):
        allow_public_no_auth = True

    # The app reads the opt-in from the environment. Without it an auth-disabled
    # server answers only localhost and IP-literal Host names, which also
    # refuses a same-host proxy forwarding a public name to a loopback bind.
    if allow_public_no_auth and auth_disabled:
        os.environ["LONGHOUSE_ALLOW_PUBLIC_NO_AUTH"] = "1"

    if public_intent and auth_disabled:
        if allow_public_no_auth:
            typer.secho(
                "WARNING: Public bind with auth disabled (--allow-public-no-auth).",
                fg=typer.colors.YELLOW,
            )
            typer.secho(
                "  Anyone who can reach this address has full, unauthenticated access.",
                fg=typer.colors.YELLOW,
            )
            typer.secho(
                "  Only safe behind a trusted reverse proxy that authenticates requests.",
                fg=typer.colors.YELLOW,
            )
            typer.echo("")
        else:
            typer.secho(
                "ERROR: Refusing to bind a public interface with authentication disabled.",
                fg=typer.colors.RED,
            )
            typer.echo("")
            typer.echo("  You bound a non-loopback host or set --domain, but AUTH_DISABLED=1.")
            typer.echo("  This would expose an unauthenticated server to the network.")
            typer.echo("")
            _print_public_auth_setup()
            raise typer.Exit(code=1)

    # Prevent SQLite with multiple workers (Longhouse is SQLite-only).
    if is_sqlite and workers > 1:
        typer.secho(
            "ERROR: SQLite does not support multiple workers.",
            fg=typer.colors.RED,
        )
        typer.echo("  Use --workers 1.")
        raise typer.Exit(code=1)

    # Daemon mode incompatible with reload
    if daemon and reload:
        typer.secho(
            "ERROR: --daemon and --reload cannot be used together",
            fg=typer.colors.RED,
        )
        raise typer.Exit(code=1)

    # Check if port is available
    if not _port_is_free(host, port):
        typer.secho(f"ERROR: Port {port} is already in use.", fg=typer.colors.RED)
        typer.echo(f"  Try: longhouse-server serve --port {port + 1}")
        typer.echo(f"  Or find what's using it: lsof -i :{port}")
        raise typer.Exit(code=1)

    # Persist public domain to config if provided, then load from config as fallback.
    from zerg.cli.config_file import load_config
    from zerg.cli.config_file import save_loaded_config

    file_cfg = load_config()
    if domain:
        public_url = f"https://{domain}"
        file_cfg.server.host = host
        file_cfg.server.port = port
        file_cfg.server.public_url = public_url
        save_loaded_config(file_cfg)
    else:
        public_url = file_cfg.server.public_url

    public_url = _apply_runtime_public_url(public_url, force=bool(domain))

    is_public_interface = host in ("0.0.0.0", "::", "")
    lan_ip = _get_lan_ip() if is_public_interface else None
    if is_public_interface:
        tailscale_ip = _get_tailscale_ip()
    else:
        # Bound to one address: the Tailscale one, if that is what was asked for.
        tailscale_ip = host if classify_host(host) is HostClass.TAILSCALE and ":" not in host else None

    # Check for bundled frontend (importing zerg.main also validates the environment)
    try:
        from zerg.main import FRONTEND_DIST_DIR
        from zerg.main import FRONTEND_SOURCE
    except RuntimeError as error:
        _exit_on_invalid_config(error, public_intent=public_intent)

    has_frontend = FRONTEND_DIST_DIR is not None
    frontend_source = FRONTEND_SOURCE

    if not has_frontend:
        typer.secho(
            "WARNING: Frontend not found. API will work but no web UI.",
            fg=typer.colors.YELLOW,
        )
        typer.echo("  If you installed from PyPI, this may be a packaging issue.")
        typer.echo("  From source: cd web && bun run build")
        typer.echo("")

    _ensure_runtime_daemons()

    typer.echo("Starting Longhouse server...")
    typer.echo(f"  Database: {_mask_db_url(db_url)} (SQLite)")
    typer.echo(f"  Frontend: {frontend_source}")
    if daemon:
        typer.echo("  Daemon: yes")
    if reload:
        typer.echo("  Reload: enabled")
    typer.echo("")

    typer.secho(f"  Local:    http://127.0.0.1:{port}/", fg=typer.colors.GREEN)
    if lan_ip:
        typer.secho(f"  LAN:      http://{lan_ip}:{port}/", fg=typer.colors.GREEN)
    if tailscale_ip:
        typer.secho(f"  Tailscale: http://{tailscale_ip}:{port}/", fg=typer.colors.GREEN)
    if public_url:
        typer.secho(f"  Public:   {public_url}/", fg=typer.colors.CYAN)
    typer.echo("")

    typer.echo("  To connect this machine:")
    typer.secho(f"    longhouse auth --url http://127.0.0.1:{port}", fg=typer.colors.BRIGHT_BLACK)
    if tailscale_ip:
        typer.echo("  To connect another machine on your tailnet (http is fine, WireGuard encrypts it):")
        typer.secho(f"    longhouse auth --url http://{tailscale_ip}:{port}", fg=typer.colors.BRIGHT_BLACK)
    if public_url and public_url.startswith("https://"):
        typer.echo("  To connect from any machine (via your domain):")
        typer.secho(f"    longhouse auth --url {public_url}", fg=typer.colors.BRIGHT_BLACK)
    typer.echo("")

    warn_plain_http_bind(host, public_url)

    try:
        from zerg.cli.acquisition import emit_acquisition_event_once
        from zerg.cli.acquisition import first_run_notice

        notice = first_run_notice("serve_started")
        if notice:
            typer.secho(notice, fg=typer.colors.BRIGHT_BLACK, err=True)
        topology = "demo" if demo or demo_fresh else ("self_host_runtime" if public_url or is_public_interface else "local_runtime")
        emit_acquisition_event_once(
            "serve_started",
            "runtime_first_start",
            command="serve",
            topology=topology,
            props={"daemon": daemon, "public_bind": is_public_interface},
        )
    except Exception:
        pass

    # Daemonize if requested (Unix only)
    if daemon:
        if sys.platform == "win32":
            typer.secho(
                "ERROR: Daemon mode not supported on Windows",
                fg=typer.colors.RED,
            )
            typer.echo("  Use a service manager like NSSM instead")
            raise typer.Exit(code=1)

        typer.echo(f"Starting daemon... (log: {_get_log_file()})")
        typer.echo("  The first start after an install or upgrade can take a minute.")
        _daemonize(host=host, port=port)

    uvicorn_options: dict = dict(
        host=host,
        port=port,
        log_level="info",
        # Per-request access logs (presence/heartbeat polls) drown the
        # structured application records in the journal; uvicorn.error still
        # logs real server failures. Uvicorn's own log config is applied at
        # startup, so suppressing uvicorn.access in configure_logging is not
        # enough. The audit trail is AccessLogMiddleware, which logs the same
        # request facts with the poll paths filtered out.
        access_log=False,
        # Machine Agent control uses an app-level heartbeat. Uvicorn protocol
        # pings have been flaky behind hosted proxies for non-browser clients,
        # and the control route has its own receive timeout for stale sockets.
        ws_ping_interval=None,
        # Session event streams never close on their own, so an unbounded
        # graceful shutdown waited out the whole deploy stop timeout (20 s)
        # before SIGKILL. In-flight writes finish well inside this; the
        # announcement on SIGTERM ends the streams, so clients reconnect to
        # the new process.
        timeout_graceful_shutdown=5,
        # Uvicorn's default closes an idle keep-alive connection after 5 s. A
        # client or proxy reusing it at that moment gets a reset instead of an
        # answer (a producer reporting every 5 s hit it: "socket hang up"), and
        # proxies keep upstream connections for minutes. Outlast them; the E2E
        # backend (e2e/spawn-test-backend.js) runs with the same value.
        timeout_keep_alive=HTTP_KEEP_ALIVE_SECONDS,
    )
    run_runtime_server("zerg.main:app", reload=reload, **uvicorn_options)


_SEVERITY_COLOR = {
    "green": typer.colors.GREEN,
    "yellow": typer.colors.YELLOW,
    "red": typer.colors.RED,
    "gray": typer.colors.BRIGHT_BLACK,
}

_SEVERITY_SYMBOL = {
    "green": "●",
    "yellow": "▲",
    "red": "✖",
    "gray": "○",
}


@app.command()
def status(
    verbose: bool = typer.Option(False, "--verbose", "-v", help="Show full detail"),
    json_output: bool = typer.Option(False, "--json", help="Machine-readable JSON"),
) -> None:
    """Show local Longhouse health.

    One-line summary by default. Use --verbose for detail or --json for scripts.
    Exit code 0 = healthy or uninstalled, 1 = needs attention.
    """
    import json as json_mod

    from zerg.services.local_health import collect_local_health

    health = collect_local_health()

    if json_output:
        typer.echo(json_mod.dumps(health, indent=2))
        if health["health_state"] in ("broken", "degraded"):
            raise typer.Exit(code=1)
        return

    severity = health["severity"]
    state = health["health_state"]
    headline = health["headline"]
    color = _SEVERITY_COLOR.get(severity, typer.colors.WHITE)
    symbol = _SEVERITY_SYMBOL.get(severity, "?")

    # Target URL for context
    launch = health.get("launch_readiness") or {}
    target_url = launch.get("stored_url")
    machine_name = launch.get("machine_name")
    suffix_parts = []
    if machine_name:
        suffix_parts.append(machine_name)
    if target_url:
        suffix_parts.append(f"→ {target_url}")
    suffix = f"  ({', '.join(suffix_parts)})" if suffix_parts else ""

    typer.secho(f"{symbol} {headline}{suffix}", fg=color)

    if verbose:
        typer.echo("")

        # Service
        service = health.get("service") or {}
        service_status = service.get("status", "unknown")
        typer.echo(f"  Engine service: {service_status}")
        if service.get("service_file"):
            typer.echo(f"  Service file:   {service['service_file']}")

        # Engine status
        engine = health.get("engine_status") or {}
        if engine.get("exists"):
            age = engine.get("age_seconds")
            age_str = f"{age}s ago" if age is not None else "unknown"
            typer.echo(f"  Engine status:  {engine['path']} ({age_str})")
            payload = engine.get("payload") or {}
            if payload.get("spool_pending_count"):
                typer.echo(f"  Spool pending:  {payload['spool_pending_count']}")
            if payload.get("spool_dead_count"):
                typer.secho(f"  Spool dead:     {payload['spool_dead_count']}", fg=typer.colors.RED)
        else:
            typer.echo(f"  Engine status:  not found ({engine.get('path', '~/.longhouse/agent/engine-status.json')})")

        # Outbox
        outbox = health.get("outbox") or {}
        count = outbox.get("file_count", 0)
        if count > 0:
            oldest = outbox.get("oldest_age_seconds")
            oldest_str = f", oldest {oldest}s" if oldest is not None else ""
            typer.echo(f"  Outbox:         {count} files{oldest_str}")

        # Reasons and actions
        reasons = health.get("reasons") or []
        actions = health.get("suggested_actions") or []
        if reasons:
            typer.echo("")
            typer.echo("  Issues:")
            for reason in reasons:
                typer.echo(f"    - {reason}")
        if actions:
            typer.echo("")
            typer.echo("  Suggested:")
            for action in actions:
                typer.echo(f"    {action}")

    elif state in ("broken", "degraded"):
        actions = health.get("suggested_actions") or []
        if actions:
            typer.echo(f"  → {actions[0]}")

    if state in ("broken", "degraded"):
        raise typer.Exit(code=1)


@app.command(name="hash-password")
def hash_password(
    password: Optional[str] = typer.Option(
        None,
        "--password",
        help="Password to hash. Omit to be prompted (hidden input, recommended).",
    ),
) -> None:
    """Generate a LONGHOUSE_PASSWORD_HASH for password auth.

    Prints a pbkdf2_sha256 hash. Use it to enable auth on a public bind:

        export LONGHOUSE_PASSWORD_HASH="$(longhouse-server hash-password)"

    The plaintext password is never stored or logged.
    """
    if password is None:
        # Prompt on stderr so stdout stays clean for $(longhouse-server hash-password).
        password = typer.prompt("Password", hide_input=True, confirmation_prompt=True, err=True)

    if not password:
        typer.secho("ERROR: password must not be empty", fg=typer.colors.RED, err=True)
        raise typer.Exit(code=1)

    from zerg.cli.server_service import hash_password as _hash

    # Print only the hash on stdout so it can be captured by $(...).
    typer.echo(_hash(password))


def _wait_for_health(port: int, timeout: float = 60.0) -> bool:
    import httpx

    deadline = time.time() + timeout
    while time.time() < deadline:
        try:
            if httpx.get(f"http://127.0.0.1:{port}/api/health", timeout=2, trust_env=False).status_code == 200:
                return True
        except Exception:
            pass
        time.sleep(1)
    return False


def init(
    host: str = typer.Option("0.0.0.0", "--host", help="Address to serve on (0.0.0.0: every interface)"),
    port: int = typer.Option(8080, "--port", "-p", help="Port to serve on"),
    domain: Optional[str] = typer.Option(None, "--domain", help="Public hostname behind your https proxy, if any"),
    service: bool = typer.Option(True, "--service/--no-service", help="Start Longhouse now and at every boot"),
    reset_password: bool = typer.Option(False, "--reset-password", help="Choose a new password"),
) -> None:
    """Set up a self-hosted Runtime Host that survives restarts and reboots.

    Saves the password hash and two generated secrets to ~/.longhouse/server.env
    (readable only by you), which `longhouse-server serve` reads on every start,
    then installs a service that runs `serve` at boot (systemd, or launchd on
    macOS). Run it again any time; it keeps what it saved. Non-interactive:
    set LONGHOUSE_PASSWORD.
    """
    from zerg.cli import server_service

    existing = server_service.read_server_env()
    password = os.environ.get("LONGHOUSE_PASSWORD") or None
    needs_password = reset_password or not (existing.get("LONGHOUSE_PASSWORD_HASH") or os.environ.get("LONGHOUSE_PASSWORD_HASH"))
    if needs_password and not password:
        if not sys.stdin.isatty():
            typer.secho("ERROR: no terminal to ask for a password. Set LONGHOUSE_PASSWORD and run again.", fg=typer.colors.RED)
            raise typer.Exit(code=1)
        password = typer.prompt("Choose a password for the web UI", hide_input=True, confirmation_prompt=True)
    if needs_password and not password:
        typer.secho("ERROR: password must not be empty", fg=typer.colors.RED)
        raise typer.Exit(code=1)
    _, changed = server_service.ensure_secrets(password if needs_password else None, reset_password=reset_password)
    path = server_service.server_env_path()
    if changed:
        typer.secho(f"[OK] Saved {', '.join(changed)} to {path} (readable only by you)", fg=typer.colors.GREEN)
    else:
        typer.secho(f"[OK] Keeping the password and secrets in {path}", fg=typer.colors.GREEN)

    local_url = f"http://127.0.0.1:{port}"
    if not service:
        typer.echo("")
        typer.echo("Start it (it reads the saved secrets; nothing to export):")
        typer.secho(
            f"  longhouse-server serve --host {host} --port {port}{f' --domain {domain}' if domain else ''}", fg=typer.colors.BRIGHT_BLACK
        )
        return

    plan = server_service.plan_service(host, port, domain)
    if plan.kind == "none":
        typer.secho(f"[--] {plan.note}", fg=typer.colors.YELLOW)
        return
    failures = server_service.install_service(plan)
    if failures:
        typer.secho(f"[WARN] Wrote {plan.path}, but starting it failed:", fg=typer.colors.YELLOW)
        for failure in failures:
            typer.echo(f"  {failure}")
        if plan.kind == "systemd-user":
            typer.echo("  A user service needs a login session (SSH or desktop, not su). Or run init as root for a system service.")
        raise typer.Exit(code=1)
    typer.secho(f"[OK] Installed {plan.path} ({plan.kind}); Longhouse starts at boot", fg=typer.colors.GREEN)
    if plan.note:
        typer.secho(f"[--] {plan.note}", fg=typer.colors.YELLOW)
    if _wait_for_health(port):
        typer.secho(f"[OK] Longhouse is up at {local_url}", fg=typer.colors.GREEN)
    else:
        typer.secho(f"[WARN] Longhouse did not answer at {local_url} within a minute", fg=typer.colors.YELLOW)
        typer.echo(
            f"  Logs: {'journalctl --user' if plan.kind == 'systemd-user' else 'journalctl'} -u longhouse-server"
            if plan.kind != "launchd"
            else f"  Logs: {_get_log_file()}"
        )
        raise typer.Exit(code=1)
    tailscale_ip = _get_tailscale_ip()
    lan_ip = _get_lan_ip()
    typer.echo("")
    typer.echo("Connect a machine (run on it):")
    if domain:
        typer.secho(f"  longhouse auth --url https://{domain}", fg=typer.colors.BRIGHT_BLACK)
    if tailscale_ip:
        typer.secho(f"  longhouse auth --url http://{tailscale_ip}:{port}", fg=typer.colors.BRIGHT_BLACK)
    if lan_ip and not domain:
        typer.secho(
            f"  longhouse auth --url http://{lan_ip}:{port} --allow-insecure-http   (plain http on your LAN)", fg=typer.colors.BRIGHT_BLACK
        )


# Export for main.py
__all__ = ["app", "serve", "status", "hash_password", "init"]
