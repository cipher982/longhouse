"""Provider drivers and the scratch stack they run against: Runtime Host, scripted model, per-provider home setup."""

from __future__ import annotations

import contextlib
import functools
import json
import os
import re
import shlex
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from zerg.qa import scripted_model_profiles
from zerg.qa.runtime_host import find_longhouse_server_binary
from zerg.qa.scripted_model_server import Pacing
from zerg.qa.terminal_truth_pty import _AMBIENT_KEEP  # noqa: F401 - re-exported through terminal_truth
from zerg.qa.terminal_truth_pty import _AMBIENT_PREFIXES  # noqa: F401 - re-exported through terminal_truth
from zerg.qa.terminal_truth_pty import SERVER_ROOT
from zerg.qa.terminal_truth_pty import clean_environ
from zerg.qa.terminal_truth_pty import scrub_ambient_environment


def _free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


def _post_json(url: str, payload: dict[str, Any]) -> dict[str, Any]:
    request = urllib.request.Request(url, data=json.dumps(payload).encode(), headers={"Content-Type": "application/json"}, method="POST")
    with urllib.request.urlopen(request, timeout=15) as response:
        return json.loads(response.read())


class ScratchRuntimeHost:
    """A loopback ``longhouse-server serve`` on its own database and HOME. Auth is off on loopback."""

    def __init__(self, root: Path, extra_environment: dict[str, str] | None = None, *, device_id: str = "terminal-truth") -> None:
        self.root = root
        self.log_path = root / "runtime-host.log"
        self.device_id = device_id
        self.extra_environment = dict(extra_environment or {})  # a mutation test shadows ``zerg`` with a patched copy here
        self.process: subprocess.Popen[bytes] | None = None
        self.url = ""
        self.token = ""

    def start(self) -> None:
        home = self.root / "host-home"
        home.mkdir(parents=True, exist_ok=True)
        data_dir = self.root / "data"
        objects_root = data_dir / "objects-v2"
        objects_root.mkdir(parents=True, exist_ok=True)
        port = _free_port()
        environment = scripted_model_profiles.credential_free_environment(reject_ambient_credentials=False)
        environment.update(HOME=str(home), LLM_DISABLED="1", SKIP_DEMO_SEED="1", ENVIRONMENT="test:e2e")
        scrub_ambient_environment(environment)
        # Recall is not what a cell measures, and its embedding lane costs every host a 600 MB model, 0.9 GiB of memory
        # and four inference threads from its first session (measured 2026-11-13: host 184 MiB without, 1.1 GiB with).
        # The embedding shard opts in and lifts the projector pause in terminal_truth_parallel.
        environment.update(
            AUTH_DISABLED="1",
            DATA_DIR=str(data_dir),
            LONGHOUSE_DATA_DIR=str(data_dir),
            LONGHOUSE_OBJECTS_ROOT=str(objects_root),
            MODELS_CONFIG_PATH=str(SERVER_ROOT.parent / "config" / "models.json"),
            LONGHOUSE_EMBEDDING_PROJECTOR_DISABLED="1",
            # host_publishes counts the host's per-preview publish lines, logged at debug.
            RUST_LOG="info,live_transcript=debug",
        )
        environment.update(self.extra_environment)
        executable = find_longhouse_server_binary(SERVER_ROOT.parent)
        log = self.log_path.open("wb")
        self.process = subprocess.Popen(
            [
                str(executable),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(port),
                "--database",
                str(self.root / "runtime-host.db"),
            ],
            cwd=SERVER_ROOT.parent,
            env=environment,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.url = f"http://127.0.0.1:{port}"
        deadline = time.monotonic() + 90
        while time.monotonic() < deadline:
            if self.process.poll() is not None:
                raise RuntimeError(f"scratch Runtime Host exited ({self.process.returncode}); see {self.root / 'runtime-host.log'}")
            with contextlib.suppress(OSError, urllib.error.URLError):
                with urllib.request.urlopen(f"{self.url}/api/health", timeout=2):
                    pass
                break
            time.sleep(0.2)
        else:
            raise RuntimeError("scratch Runtime Host did not answer /api/health")
        self.token = mint_device_token(self.url, self.device_id)

    def stop(self) -> None:
        _stop_group(self.process)


def mint_device_token(url: str, device_id: str) -> str:
    return str(_post_json(f"{url}/api/devices/tokens", {"device_id": device_id, "name": device_id})["token"])


ATTACH_WAIT_S = 20.0  # how long a pass keeps asking a busy shared host to let it in


class AttachedRuntimeHost:
    """A Runtime Host somebody else started (``terminal_truth_parallel`` starts one for a whole run), used as one more machine.

    Production is one host carrying many sessions from many machines, and so is a run: every shard's Machine Agent connects
    to the same host under its own device id. Starting a host per shard cost 0.9 GiB and about 10 s each, 61 times a run.
    """

    def __init__(self, url: str, log_path: Path, device_id: str) -> None:
        self.url, self.log_path, self.device_id = url.rstrip("/"), log_path, device_id
        self.root = log_path.parent
        self.token = ""

    def start(self) -> None:
        # A host that is carrying other shards can refuse a request while it is busy (HTTP 503 when its catalog's read
        # lane is full). 2026-11-13, twelve shards on six hosts: one pass in 61 failed its setup on the first refusal.
        deadline = time.monotonic() + ATTACH_WAIT_S
        while True:
            try:
                with urllib.request.urlopen(f"{self.url}/api/health", timeout=5):
                    pass
                self.token = mint_device_token(self.url, self.device_id)
                return
            except urllib.error.HTTPError as exc:
                if exc.code != 503 or time.monotonic() >= deadline:
                    raise
            time.sleep(0.5)

    def stop(self) -> None:
        pass  # not this pass's to stop


def _stop_group(process: subprocess.Popen[Any] | None) -> None:
    if process is None or process.poll() is not None:
        return
    with contextlib.suppress(ProcessLookupError, PermissionError):
        os.killpg(process.pid, signal.SIGTERM)
    try:
        process.wait(timeout=8)
    except subprocess.TimeoutExpired:
        with contextlib.suppress(ProcessLookupError, PermissionError):
            os.killpg(process.pid, signal.SIGKILL)
    try:
        process.wait(timeout=5)
    except subprocess.TimeoutExpired:
        # SIGKILL is pending but the process is still in the kernel (a process stuck in disk wait cannot be reaped
        # until the disk answers). Carry on: the pass is over, and one unkillable host must not discard the run.
        print(f"terminal truth: process {process.pid} did not exit after SIGKILL; continuing", flush=True)


def pace_json(pace: Pacing) -> dict[str, Any]:
    return {
        "tokens": pace.tokens,
        "rate": pace.rate,
        "initial_delay": pace.initial_delay,
        "marker_every": pace.marker_every,
        "marker_prefix": pace.marker_prefix,
        "reasoning_tokens": pace.reasoning_tokens,
    }


def _first_agent_request(turns: Sequence[dict[str, Any]], turn_ids: Sequence[str]) -> dict[str, Any] | None:
    # Title and routing calls also contain the user's nonce. Prefer the first
    # request with the agent's tools, falling back to the first for a tool-free agent.
    matched = [t for t in turns if t["turn_id"] in turn_ids]
    return next((t for t in matched if t["has_tools"]), matched[0] if matched else None)


class ScriptedModel:
    """The scripted model server as a child process, holding every turn of a pass (one per cell, matched by its nonce)."""

    def __init__(self, root: Path, turns: Sequence[dict[str, Any]], *, log_all_frames: bool = False) -> None:
        self.root = root
        self.log_all_frames = log_all_frames
        self.script = root / "scripted-model.json"
        self.script.write_text(json.dumps({"turns": list(turns)}))
        self.process: subprocess.Popen[bytes] | None = None
        self.endpoint = ""
        self._log = open(root / "model.log", "wb")  # noqa: SIM115 - held for the child's life, closed in stop()

    def start(self, *, dump_dir: Path | None = None) -> None:
        requests = dump_dir or os.environ.get("TT_DUMP_REQUESTS_DIR")
        port_file = self.root / "model.port"
        environment = clean_environ(PYTHONPATH=str(SERVER_ROOT))  # not the caller's shell: no hook URL or token
        # Only the model observer gets the expected text. The provider must
        # receive it from its real Longhouse launch path.
        contract = json.loads((SERVER_ROOT / "zerg/config/coordination_contract.json").read_text())
        environment["TT_OBSERVE_TEXT"] = contract["session_start"]
        self.process = subprocess.Popen(
            [
                sys.executable,
                "-m",
                "zerg.qa.scripted_model_server",
                "--port-file",
                str(port_file),
                "--script",
                str(self.script),
                "--receipt-file",
                str(self.root / "model-receipt.json"),
                "--stream-log",
                str(self.root / "model-stream.jsonl"),
                *(["--stream-log-all"] if self.log_all_frames else []),
                *(["--dump-requests", str(requests)] if requests else []),
            ],
            cwd=SERVER_ROOT,
            env=environment,
            stdout=self._log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        deadline = time.monotonic() + 15
        while not port_file.exists() and time.monotonic() < deadline:
            time.sleep(0.05)
        if not port_file.exists():
            raise RuntimeError("scripted model server did not publish a port")
        self.endpoint = f"http://127.0.0.1:{port_file.read_text().strip()}"

    def stop(self) -> None:
        _stop_group(self.process)
        self._log.close()

    def sent_times(self, markers: Sequence[str]) -> dict[str, float | None]:
        """When the model server wrote the first frame carrying each marker to the provider (monotonic)."""

        seen: dict[str, float | None] = dict.fromkeys(markers)
        log = self.root / "model-stream.jsonl"
        if log.exists():
            for line in log.read_text().splitlines():
                row = json.loads(line)
                for marker in markers:
                    if seen[marker] is None and marker in row["frame"]:
                        seen[marker] = row["t"]
        return seen

    def served_requests(self, turn_ids: Sequence[str] | None = None) -> int:
        """Requests the model served, all of them or only those that matched one of ``turn_ids``."""

        with contextlib.suppress(OSError, ValueError, KeyError):
            receipt = json.loads((self.root / "model-receipt.json").read_text())
            if turn_ids is None:
                return int(receipt["scripted_model"]["served_requests"])
            return sum(1 for r in receipt["requests"] if r["status"] == "served" and r["matched_turn_id"] in turn_ids)
        return 0

    def first_request_has_session_note(self, turn_ids: Sequence[str]) -> bool | None:
        """Check only the first agent request, before any replies or tool results."""

        with contextlib.suppress(OSError, ValueError, KeyError):
            with urllib.request.urlopen(f"{self.endpoint}/_scripted_model/ledger", timeout=5) as response:
                turns = json.load(response)["turns"]
            first = _first_agent_request(turns, turn_ids)
            return first["observed_text"] if first is not None else None
        return None

    def received_requests(self, turn_ids: Sequence[str]) -> int:
        """Requests that reached the model for one of ``turn_ids``, answered yet or not."""

        with contextlib.suppress(OSError, ValueError, KeyError):
            receipt = json.loads((self.root / "model-receipt.json").read_text())
            return sum(1 for r in receipt["requests"] if r["matched_turn_id"] in turn_ids)
        return 0


@dataclass(frozen=True)
class ProviderDriver:
    provider: str
    binary: str
    ready_text: str  # on screen when the TUI accepts a prompt; never empty, so readiness is always checked
    argv: Callable[[Path, Path], list[str]]  # (binary, workspace) -> argv
    answers: tuple[tuple[str, bytes], ...] = ()  # (screen text, keys): startup prompts the harness answers once

    def __post_init__(self) -> None:
        if not self.ready_text.strip():
            raise ValueError(f"{self.provider}: a driver must name text that proves a ready prompt (an empty string checks nothing)")


# Codex's shell sandbox. On macOS it is Seatbelt and works. On Linux it is bubblewrap, which an unprivileged container
# cannot start: on the CI runner every command the scripted model asked for failed with "bwrap: Failed to make / slave:
# Permission denied", so the tool result never carried the tool token and the second message of the two-message scenario
# was never served (codex/helm, 4 of 8 markers, runs 43296023463 and 43306143036, 2026-11-12). The only commands in these
# cells are the scripted model's `echo` lines, in a scratch home, so where the sandbox cannot start they run without it.
CODEX_SANDBOX_WORKS = sys.platform == "darwin"
# Helm starts Codex through `longhouse codex`, which takes this flag and no other sandbox setting.
CODEX_HELM_FLAGS: tuple[str, ...] = () if CODEX_SANDBOX_WORKS else ("--dangerously-bypass-approvals-and-sandbox",)

# Helm adds no permission flag of its own, so the cells' Helm launches stand in for a user who chose to skip permission
# prompts: the scripted model's tool calls would otherwise sit at a prompt nobody answers. Claude has no pass-through on
# `longhouse claude`, so its choice is the user's own settings (seeded by `prepare_claude_profile`); Antigravity takes the flag
# as the user would type it after `--`.
ANTIGRAVITY_HELM_USER_ARGS: tuple[str, ...] = ("--", "--dangerously-skip-permissions")
# Cursor the same way: `--force` runs commands without asking, as a user who chose it types after `--`.
CURSOR_HELM_USER_ARGS: tuple[str, ...] = ("--", "--force")

# Named cursor-agent: the Machine Agent counts a Cursor Helm session as live only when its provider process's command
# line contains "cursor-agent" (managed_cursor_helm_scan.rs), as a real one does.
FAKE_CURSOR_AGENT = Path(__file__).resolve().parent / "fake_cursor" / "cursor-agent"

PROVIDERS: dict[str, ProviderDriver] = {
    "claude": ProviderDriver(
        "claude",
        "claude",
        'Try "',
        lambda b, w: [str(b)],
        answers=(("I am using this for local development", b"\r"),),  # Helm's development-channel warning
    ),
    "codex": ProviderDriver(
        "codex",
        "codex",
        "Ask Codex",
        lambda b, w: [
            str(b),
            "--no-alt-screen",
            "--ask-for-approval",
            "never",
            "--sandbox",
            "read-only" if CODEX_SANDBOX_WORKS else "danger-full-access",
            "-C",
            str(w),
        ],
    ),
    "opencode": ProviderDriver(
        "opencode",
        "opencode",
        "ctrl+p commands",
        lambda b, w: [str(b), "--model", "longhouse-mock/mock-model", str(w), "--pure"],
    ),
    # Pi and OMP draw no prompt word. Their footer names the active model once the TUI has loaded it, which also proves
    # the scripted model was selected.
    "pi": ProviderDriver(
        "pi", "pi", "(longhouse-mock) mock-model", lambda b, w: [str(b), "--provider", "longhouse-mock", "--model", "mock-model"]
    ),
    "omp": ProviderDriver("omp", "omp", "Longhouse mock", lambda b, w: [str(b), "--model", "longhouse-mock/mock-model"]),
    "antigravity": ProviderDriver(
        "antigravity", "agy", "Gemini API key", lambda b, w: [str(b)], answers=(("Yes, I trust this folder", b"\r"),)
    ),
}

# Cursor's CLI reaches only Cursor's servers, so the scripted model cannot stand in for its model inside the real binary.
# Its cells run a fake cursor-agent from this repo instead (fake_cursor/cursor-agent): Cursor's backend replaced by the
# scripted model, and Cursor's own side (TUI, print stream, hooks, store, projection) reproduced from real Cursor files.
# Kept out of PROVIDERS because nothing is installed for it: the binary is the repo's.
#
# With LONGHOUSE_TT_REAL_CURSOR_HOME set (make prove ARGS=--real-cursor) the slash_command cell runs the real cursor-agent
# installed in that home instead, signed in by its .config/cursor/auth.json: it bills that Cursor account, so it is opt-in
# and never part of the CI gate. It answers the workspace trust prompt as a person does.
REAL_CURSOR_HOME_ENV = "LONGHOUSE_TT_REAL_CURSOR_HOME"


def real_cursor_home() -> Path | None:
    value = os.environ.get(REAL_CURSOR_HOME_ENV, "").strip()
    return Path(value) if value else None


def _cursor_driver() -> ProviderDriver:
    home = real_cursor_home()
    if home is None:
        return ProviderDriver("cursor", str(FAKE_CURSOR_AGENT), "Fake Cursor ready", lambda b, w: [str(b), "--resume", "fake"])
    return ProviderDriver(
        "cursor",
        str(home / ".local" / "bin" / "cursor-agent"),
        "Cursor Agent",
        lambda b, w: [str(b), "--resume", "fake"],
        answers=(("Trust this workspace", b"a"),),
    )


FAKE_PROVIDERS: dict[str, ProviderDriver] = {"cursor": _cursor_driver()}


def provider_environment(provider: str, endpoint: str, script: Path, home: Path) -> dict[str, str]:
    """A credential-free environment for ``provider`` whose only reachable model is the scripted endpoint at ``endpoint``."""

    profiles = scripted_model_profiles
    saved = {k: os.environ.get(k) for k in (profiles.SCRIPTED_MODEL_BASE_URL_ENV, profiles.SCRIPTED_MODEL_SCRIPT_ENV)}
    os.environ[profiles.SCRIPTED_MODEL_BASE_URL_ENV] = endpoint
    os.environ[profiles.SCRIPTED_MODEL_SCRIPT_ENV] = str(script)
    try:
        if provider in profiles.SCRIPTED_MODEL_API_KEY_BY_PROVIDER:
            environment = profiles.scripted_model_environment(provider)
        else:
            environment = profiles.credential_free_environment(reject_ambient_credentials=False)
            environment[profiles.SCRIPTED_MODEL_BASE_URL_ENV] = endpoint
    finally:
        for key, value in saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
    for name in [
        n
        for n in environment
        if n.startswith(("CLAUDECODE", "CLAUDE_CODE", "CODEX_", "OMP_")) and n not in {"CODEX_API_KEY", "CODEX_MODEL"}
    ]:
        environment.pop(name)
    scrub_ambient_environment(environment)
    if provider == "omp":
        environment["OMP_SKIP_SETUP"] = "1"  # a fresh HOME otherwise shows a setup wizard that swallows input
    environment[profiles.SCRIPTED_MODEL_BASE_URL_ENV] = endpoint
    if provider in FAKE_PROVIDERS:  # no model to point at the scripted endpoint; the profile would also set HOME
        environment["HOME"] = str(home)
        if provider == "cursor" and (signed_in := real_cursor_home()) is not None:
            auth = home / ".config" / "cursor" / "auth.json"
            auth.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(signed_in / ".config" / "cursor" / "auth.json", auth)
            auth.chmod(0o600)
    else:
        profiles.configure_scripted_model_profile(provider, home, environment)
    if provider == "opencode":
        # Fail closed: only the scripted provider is enabled, so no built-in provider (OpenRouter and the like) can be chosen.
        config = home / ".config" / "opencode" / "opencode.json"
        value = json.loads(config.read_text())
        value["enabled_providers"] = [profiles.SCRIPTED_MODEL_PROVIDER]
        value["model"] = f"{profiles.SCRIPTED_MODEL_PROVIDER}/{profiles.SCRIPTED_MODEL_NAME}"
        config.write_text(json.dumps(value, indent=2))
    return environment


@functools.cache
def _version(binary: str) -> str | None:
    """The first line of ``binary --version``. Asked once a process: every cell asked again, and a provider CLI takes up to a second to say."""

    try:
        out = subprocess.run([binary, "--version"], capture_output=True, text=True, timeout=15, env=clean_environ()).stdout.strip()
    except (OSError, subprocess.SubprocessError):
        return None
    return out.splitlines()[0] if out else None


def _prepare_provider(
    provider: str, modes: set[str], *, home: Path, root: Path, cli: Path | None, binary: str, penv: dict[str, str], workspace_root: Path
) -> None:
    """Set one provider up inside the pass's HOME (config, login, hooks) before the Machine Agent starts."""

    if provider == "codex":
        from zerg.qa.codex_auth import login_with_api_key

        key = penv.pop("CODEX_API_KEY")
        login_with_api_key(Path(binary), api_key=key, environment=penv, cwd=workspace_root, timeout=30)
    if provider == "claude":
        onboard_claude(Path(binary), home=home, root=root, penv=penv, workspace_root=workspace_root)
        settings = Path(penv["CLAUDE_CONFIG_DIR"]) / "settings.json"
        current = json.loads(settings.read_text()) if settings.exists() else {}
        current["skipDangerousModePermissionPrompt"] = True  # the Bypass Permissions screen (default mode: prepare_claude_profile)
        settings.write_text(json.dumps(current))
        # Console advertises claude.turn_start only once the lifecycle hook is in settings.json (Helm installs it at launch).
        if cli is None:
            raise RuntimeError("the native longhouse CLI is needed to install the Claude lifecycle hook")
        subprocess.run(
            [str(cli), "claude", "configure", "--claude-dir", penv["CLAUDE_CONFIG_DIR"]],
            env=penv,
            check=True,
            capture_output=True,
            timeout=60,
        )
    if provider == "cursor" and "console" in modes:
        if cli is None:
            raise RuntimeError("the native longhouse CLI is needed to install the Cursor lifecycle hook")
        subprocess.run(
            [str(cli), "cursor", "configure", "--cursor-dir", str(home / ".cursor")],
            env=penv,
            check=True,
            capture_output=True,
            timeout=60,
        )
    if provider == "antigravity" and "helm" in modes:
        _install_antigravity_hook(home, penv)
    if provider == "pi":
        agent_dir = home / ".pi" / "agent"  # Console launches `pi` with no --model; pin the fake or Pi tries OpenRouter
        agent_dir.mkdir(parents=True, exist_ok=True)
        (agent_dir / "settings.json").write_text(json.dumps({"defaultProvider": "longhouse-mock", "defaultModel": "mock-model"}))
    if provider == "omp":
        # The state that made the launcher pick a session directory OMP does not write: XDG_DATA_HOME unset and
        # ~/.local/share/omp present. Linux runners have it; the harness HOME must too, or the gate cannot see that defect.
        (home / ".local" / "share" / "omp").mkdir(parents=True, exist_ok=True)
    if provider == "opencode":
        preinstall_opencode_plugin(binary, home / ".config" / "opencode")


PROFILE_CACHE_ENV = "TT_PROFILE_CACHE"
OPENCODE_PLUGIN = "@opencode-ai/plugin"


def _npm_install_opencode_plugin(version: str, directory: Path) -> None:
    npm = shutil.which("npm")
    if npm is None:
        raise RuntimeError(f"npm is needed to put {OPENCODE_PLUGIN} in the OpenCode config directory")
    directory.mkdir(parents=True, exist_ok=True)
    argv = [npm, "install", "--no-audit", "--no-fund", "--ignore-scripts", "--save-exact", "--loglevel=error"]
    done = subprocess.run(
        [*argv, f"{OPENCODE_PLUGIN}@{version}"], cwd=directory, env=clean_environ(), capture_output=True, text=True, timeout=180
    )
    if done.returncode != 0:
        raise RuntimeError(f"npm could not install {OPENCODE_PLUGIN}@{version}: {(done.stderr or done.stdout).strip()[-400:]}")


def preinstall_opencode_plugin(binary: str, config_dir: Path) -> str:
    """OpenCode's plugin package in its config directory before OpenCode first starts, as on a machine that ran it before.

    On a config directory without it, OpenCode (1.19) adds ``@opencode-ai/plugin`` there at startup with npm's Arborist,
    inside the server process, and holds the first prompt until that finishes. On the proof host it held the server's
    JavaScript thread for over 90 s (2026-12-08: 3 GB resident, a whole core): the bridge's health checks timed out so
    the Runtime Host never offered send_input, a send timed out, or the first prompt waited and the scripted model got
    no request. Every pass is a fresh HOME, so every OpenCode cell paid for a first run that a user pays once. OpenCode
    skips the install when the directory has ``node_modules`` and a lock file naming every package.json dependency.

    With ``TT_PROFILE_CACHE`` set, the first pass installs into the cache and later passes copy it. Returns which.
    """

    version = _version(binary) or ""
    if not re.fullmatch(r"\d+\.\d+\.\d+(?:-[0-9A-Za-z.-]+)?", version):
        raise RuntimeError(f"cannot tell which {OPENCODE_PLUGIN} to install: {binary} --version said {version!r}")
    cache = os.environ.get(PROFILE_CACHE_ENV)
    if not cache:
        _npm_install_opencode_plugin(version, config_dir)
        return "installed"
    import fcntl

    kept = Path(cache) / f"opencode-plugin-{version}"
    kept.parent.mkdir(parents=True, exist_ok=True)
    how = "copied"
    with (kept.parent / "opencode-plugin.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not (kept / "made").exists():
            shutil.rmtree(kept, ignore_errors=True)
            _npm_install_opencode_plugin(version, kept / "dir")
            (kept / "made").write_text(version)  # last: an install that was cut short is made again
            how = "installed"
    shutil.copytree(kept / "dir", config_dir, symlinks=True, dirs_exist_ok=True)
    return how


def onboard_claude(binary: Path, *, home: Path, root: Path, penv: dict[str, str], workspace_root: Path) -> str:
    """Claude's first-run onboarding in this pass's HOME: done for real once a run, copied after that. Returns which.

    The onboarding drives Claude's own first-run screens (theme, API key, security notes, folder trust) and takes 13 s. A
    run did it in every pass that had a Claude cell, about twenty times (2026-11-13). With ``TT_PROFILE_CACHE`` set to a
    directory (``terminal_truth_parallel`` sets it for its shards), the first pass to get here onboards and keeps a copy of
    the profile it made; every later pass copies it and renames the first pass's directory to its own in the copy, since
    the profile records the trusted folder by path. Passes that arrive while the first is onboarding wait for it. Without
    the variable every pass onboards, as before.
    """

    from zerg.qa import live_session_toolkit as toolkit

    def onboard() -> None:
        toolkit.prepare_claude_profile(
            binary=binary, home=home, workspace=workspace_root, environment=penv, recording=root / "claude-onboarding.raw"
        )

    cache = os.environ.get(PROFILE_CACHE_ENV)
    if not cache:
        onboard()
        return "onboarded"
    import fcntl

    kept = Path(cache) / "claude"
    kept.parent.mkdir(parents=True, exist_ok=True)
    with (kept.parent / "claude.lock").open("w") as lock:
        fcntl.flock(lock, fcntl.LOCK_EX)
        if not (kept / "made.json").exists():
            onboard()
            shutil.rmtree(kept, ignore_errors=True)
            shutil.copytree(penv["CLAUDE_CONFIG_DIR"], kept / "profile", symlinks=True)
            # Written last: a copy that was cut short has no made.json and is made again.
            (kept / "made.json").write_text(json.dumps({"given": str(root), "resolved": str(root.resolve())}))
            return "onboarded"
    made = json.loads((kept / "made.json").read_text())
    config_dir = Path(penv.get("CLAUDE_CONFIG_DIR") or home / ".claude")
    shutil.copytree(kept / "profile", config_dir, symlinks=True, dirs_exist_ok=True)
    # The first pass's directory as Claude was given it and as it resolves (the scratch root can be a link), each to this
    # pass's in the same form; the longer first, since one can end with the other.
    renames = sorted({(made["resolved"], str(root.resolve())), (made["given"], str(root))}, key=lambda pair: -len(pair[0]))
    for path in config_dir.rglob("*"):
        if not path.is_file() or path.is_symlink() or path.stat().st_size > 8 * 2**20:
            continue
        try:
            text = path.read_text(encoding="utf-8")
        except (UnicodeDecodeError, OSError):
            continue
        renamed = text
        for theirs, mine in renames:
            renamed = renamed.replace(theirs, mine)
        if renamed != text:
            path.write_text(renamed, encoding="utf-8")
    penv["CLAUDE_CONFIG_DIR"] = str(config_dir)
    return "copied"


def _antigravity_hook_config(hook_script: Path) -> dict[str, Any]:
    command_prefix = shlex.quote(str(hook_script))
    return {
        "SessionStart": [
            {"type": "command", "command": f"{command_prefix} SessionStart", "timeout": 5},
        ],
        "PreInvocation": [
            {"type": "command", "command": f"{command_prefix} PreInvocation", "timeout": 5},
        ],
        "PreToolUse": [
            {
                "matcher": "*",
                "hooks": [{"type": "command", "command": f"{command_prefix} PreToolUse", "timeout": 5}],
            },
        ],
        "PostToolUse": [
            {
                "matcher": "*",
                "hooks": [{"type": "command", "command": f"{command_prefix} PostToolUse", "timeout": 5}],
            },
        ],
        "PostInvocation": [
            {"type": "command", "command": f"{command_prefix} PostInvocation", "timeout": 5},
        ],
        "Stop": [
            {"type": "command", "command": f"{command_prefix} Stop", "timeout": 5},
        ],
    }


def _install_antigravity_hook(home: Path, environment: dict[str, str]) -> None:
    """Put the Longhouse hook where `longhouse antigravity` insists on finding it, inside the isolated ``home`` only.

    Product finding: no command installs the Antigravity hook without also installing the machine service
    (`longhouse-server onboard` and `longhouse machine repair` both do), and the verifier may not import the
    subject's installer. So the harness writes the same files the installer writes: the shipped hook script (its
    source text is read from the subject's file, not imported, and fails loudly if it moves) and a global
    ``hooks.json`` entry, both under ``home``. The real script matters: on Stop it wakes the transcript shipper, which
    a no-op stub does not, and that changes the measured ship lag by seconds.
    """

    if Path(environment["HOME"]).resolve() != home.resolve():
        raise RuntimeError("refusing to install the Antigravity hook outside the isolated HOME")
    hook_file = SERVER_ROOT.parent / "config" / "longhouse-antigravity-hook.sh"
    template = hook_file.read_text() if hook_file.is_file() else None
    if not isinstance(template, str) or "__LONGHOUSE_HOME__" not in template:
        raise RuntimeError("the Antigravity hook script template moved; update _install_antigravity_hook")
    plugin = home / ".longhouse" / "managed-local" / "antigravity" / "plugins" / "longhouse-runtime"
    plugin.mkdir(parents=True)
    script = plugin / "longhouse-antigravity-hook.sh"
    script.write_text(template.replace("__LONGHOUSE_HOME__", shlex.quote(str(home / ".longhouse"))))
    script.chmod(0o755)
    (plugin / "plugin.json").write_text(json.dumps({"name": "longhouse-runtime"}) + "\n")
    hooks = home / ".gemini" / "config" / "hooks.json"
    hooks.parent.mkdir(parents=True, exist_ok=True)
    hooks.write_text(json.dumps({"longhouse-runtime": _antigravity_hook_config(script)}, indent=2) + "\n")
