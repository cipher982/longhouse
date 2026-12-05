#!/usr/bin/env python3
"""Can each provider CLI on PATH actually run a tool? One scripted turn per provider, no credentials, no network.

Covers codex, claude, opencode, pi and omp. Cursor and Antigravity have no scripted lane here, so they are not tested.

    provider_tool_smoke.py [--providers codex,claude,...] [--report FILE]

`<binary> --version` proves a provider starts, not that it works: on 2026-12-04 a Codex install that could not spawn its own
tool host passed every version check and failed every tool call. This runs each CLI headless against the loopback scripted
model (server/zerg/qa/scripted_model_server.py), which answers with one shell tool call that writes a fresh nonce to a file.
A provider passes when that file holds the nonce: the CLI started, reached the model, and executed the tool it was told to.

Callers choose which binaries are tested by what is on PATH: the cube-ws update runs this on the toolset it just built before
switching to it, and CI can run it on the provider installs it pins. `--report` writes {provider: "ok" | why it failed} as JSON,
the same shape provider_live_turns.py writes for provider_bump.py.
"""

from __future__ import annotations

import argparse
import json
import os
import secrets
import shutil
import subprocess
import sys
import tempfile
import time
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
sys.path.insert(0, str(ROOT / "server"))

from zerg.qa import codex_auth  # noqa: E402
from zerg.qa import scripted_model_profiles as profiles  # noqa: E402

TIMEOUT_S = 120
MODEL = f"{profiles.SCRIPTED_MODEL_PROVIDER}/{profiles.SCRIPTED_MODEL_NAME}"
PROVIDERS = ("codex", "claude", "opencode", "pi", "omp")
# Key variable each CLI reads; the scripted model accepts any value.
DUMMY_KEYS = {
    "claude": "ANTHROPIC_API_KEY",
    "opencode": "OPENROUTER_API_KEY",
    "pi": "OPENROUTER_API_KEY",
}


def argv_for(provider: str, prompt: str) -> list[str]:
    if provider == "codex":
        # The sandbox is not what this proves, and a CI container cannot start bubblewrap.
        return [
            "codex",
            "exec",
            "--skip-git-repo-check",
            "--dangerously-bypass-approvals-and-sandbox",
            prompt,
        ]
    if provider == "claude":
        return ["claude", "-p", prompt, "--allowedTools", "Bash"]
    if provider == "opencode":
        return ["opencode", "run", "--model", MODEL, prompt]
    return [provider, "-p", prompt, "--model", MODEL]


def tool_call_for(provider: str, command: str) -> dict:
    if provider == "codex":
        # What a real Codex model does: code mode offers every tool through one JavaScript `exec` tool, which needs the
        # codex-code-mode-host sidecar. The plain shell tool would pass on an install that lacks it.
        return {
            "type": "custom",
            "name": "exec",
            "input": f"await tools.exec_command({{cmd: {json.dumps(command)}}});",
        }
    return {"type": "shell", "name": "shell", "command": command}


def start_model(
    scratch: Path, marker: str, tool_call: dict
) -> tuple[subprocess.Popen, str]:
    script = scratch / "script.json"
    script.write_text(
        json.dumps(
            {
                "turns": [
                    {
                        "id": "smoke",
                        "match": marker,
                        "reply": "SMOKE_DONE",
                        "tool_call": tool_call,
                    }
                ]
            }
        )
    )
    port_file = scratch / "port"
    server = subprocess.Popen(
        [
            sys.executable,
            str(ROOT / "server/zerg/qa/scripted_model_server.py"),
            "--script",
            str(script),
            "--port-file",
            str(port_file),
        ],
        stdout=(scratch / "model.log").open("w"),
        stderr=subprocess.STDOUT,
    )
    for _ in range(100):
        if port_file.exists():
            return server, f"http://127.0.0.1:{port_file.read_text().strip()}"
        if server.poll() is not None:
            break
        time.sleep(0.1)
    server.kill()
    raise RuntimeError(
        "scripted model did not start: " + (scratch / "model.log").read_text()[-300:]
    )


def run_provider(provider: str) -> str | None:
    """None when the provider ran the tool, else why not."""
    binary = shutil.which(provider)
    if binary is None:
        return f"{provider} is not on PATH"
    scratch = Path(tempfile.mkdtemp(prefix=f"tool-smoke-{provider}-"))
    server = None
    try:
        nonce = secrets.token_hex(8)
        marker = f"LHSMOKE_{secrets.token_hex(8)}"
        proof = scratch / "proof.txt"
        server, endpoint = start_model(
            scratch, marker, tool_call_for(provider, f"printf %s {nonce} > {proof}")
        )
        env = {
            "PATH": os.environ["PATH"],
            "LANG": "C.UTF-8",
            "CI": "1",
            "TERM": "dumb",
            "AWS_EC2_METADATA_DISABLED": "true",
            "OMP_SKIP_SETUP": "1",
            "DISABLE_AUTOUPDATER": "1",
            profiles.SCRIPTED_MODEL_BASE_URL_ENV: endpoint,
        }
        if provider in DUMMY_KEYS:
            env[DUMMY_KEYS[provider]] = "longhouse-mock-key"
        profiles.configure_scripted_model_profile(provider, scratch / "home", env)
        work = scratch / "work"
        work.mkdir()
        if provider == "codex":
            config = scratch / "home" / ".codex" / "config.toml"
            config.write_text(
                config.read_text()
                + "\n[features]\ncode_mode = true\ncode_mode_only = true\n"
            )
            codex_auth.login_with_api_key(
                Path(binary), api_key="longhouse-mock-key", environment=env, cwd=work
            )
        prompt = f"{marker} Run the shell command you are given, then say SMOKE_DONE."
        try:
            done = subprocess.run(
                argv_for(provider, prompt),
                cwd=work,
                env=env,
                capture_output=True,
                text=True,
                timeout=TIMEOUT_S,
                stdin=subprocess.DEVNULL,
            )
        except subprocess.TimeoutExpired:
            return f"no result in {TIMEOUT_S} s"
        if proof.exists() and proof.read_text() == nonce:
            # A CLI that ran the tool and then crashed has not worked either.
            return (
                None
                if done.returncode == 0
                else f"the tool ran but the CLI exited {done.returncode}"
            )
        lines = (done.stderr + "\n" + done.stdout).splitlines()
        errors = [
            line
            for line in lines
            if any(word in line.lower() for word in ("error", "failed", "not found"))
        ]
        return (
            f"the tool did not run (exit {done.returncode}): "
            + " | ".join((errors or lines)[-3:])[:400]
        )
    finally:
        if server:
            server.terminate()
            try:
                server.wait(timeout=10)
            except subprocess.TimeoutExpired:
                server.kill()
        shutil.rmtree(scratch, ignore_errors=True)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--providers", default=",".join(PROVIDERS))
    parser.add_argument("--report", type=Path)
    args = parser.parse_args()
    results = {}
    for provider in args.providers.split(","):
        try:
            why = run_provider(provider)
        except (RuntimeError, codex_auth.CodexAuthError, OSError, ValueError) as exc:
            why = f"setup failed: {exc}"
        results[provider] = "ok" if why is None else why
        print(f"{provider}: {'ok' if why is None else 'FAILED: ' + why}", flush=True)
    if args.report:
        args.report.write_text(json.dumps(results, indent=2) + "\n")
    return 0 if all(value == "ok" for value in results.values()) else 1


if __name__ == "__main__":
    raise SystemExit(main())
