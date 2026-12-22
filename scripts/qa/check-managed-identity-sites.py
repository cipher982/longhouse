#!/usr/bin/env python3
"""Every provider must scrub ambient identity at each spawn.

The schema covers new providers. Spawn detection covers new launch paths.
Reading a retired environment key bypasses process verification.
"""

from __future__ import annotations

import re
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCHEMA = ROOT / "schemas" / "managed_providers.yml"
ENGINE_SRC = ROOT / "engine" / "src"
OVERLAY = "managed_identity.rs"
CONTRACT = "managed_identity_contract.rs"

# A launcher may only name these keys through the overlay. Hand-writing them is
# how each site drifted from the others in the first place.
GUARDED = (
    "LONGHOUSE_MANAGED_SESSION_ID",
    "LONGHOUSE_MANAGED_PROVIDER",
    "LONGHOUSE_RUN_ID",
    "LONGHOUSE_SESSION_ID",
    "LONGHOUSE_PROVIDER_SESSION_ID",
    "LONGHOUSE_CHANNEL_SESSION_ID",
    "LONGHOUSE_CLAUDE_LIVE_SOCKET",
    "LONGHOUSE_CURSOR_LAUNCH_ID",
    "LONGHOUSE_CURSOR_REGISTRATION_READY",
    "LONGHOUSE_PI_HELM_CHANNEL_TOKEN",
    "LONGHOUSE_OMP_HELM_CHANNEL_TOKEN",
)

# A provider binary is spawned through a variable naming it: `config.claude_bin`,
# `codex_bin`, `binary`. Matching the spawn rather than the module means a new
# launcher is covered the day it is written, with nothing to add to a list.
# `<name>_bin`, or a bare `binary`/`bin` resolved from a provider. Deliberately
# not `<anything>_binary`: `trampoline_binary` is not a provider, and matching it
# produced a finding that had to be waved away rather than answered.
PROVIDER_SPAWN = re.compile(
    r"Command::new\(\s*&?(?:mut\s+)?(?:config\.|state\.)?(?:\w+_bin|binary|bin)\b"
    # Cursor Helm never calls Command::new: it execve's after forkpty because the
    # child may only call async-signal-safe functions. Matching only Command::new
    # meant its entire overlay could be deleted and this check stayed green --
    # which is exactly what a reviewer demonstrated.
    r"|libc::execve"
    # The shared PTY relay execs whatever command it is handed, so its own
    # execve carries the no-identity marker and the obligation moves to every
    # caller. Anchored on building the PtyCommand rather than on the call:
    # spawn needs one however it is imported or aliased, and the function
    # that builds it is the one that must apply the overlay.
    r"|\bPtyCommand\s*\{"
    # Providers are spawned through spawn_responsibility's factories so macOS
    # charges privacy prompts to the provider, not longhouse-engine. The call
    # site is the spawn: matching only Command::new stopped checking every
    # launcher the day they moved to the factory.
    r"|\b(?:tokio_)?provider_command\("
)
SPAWN_WINDOW = 2500
NO_IDENTITY_MARKER = "no managed identity:"


def _variant(name: str) -> str:
    return "".join(part.capitalize() for part in name.split("_"))


def _launchable() -> list[str]:
    payload = yaml.safe_load(SCHEMA.read_text(encoding="utf-8"))
    return sorted(str(row["provider"]) for row in payload["providers"] if row.get("launch_local"))


def _sources() -> dict[Path, str]:
    return {
        path: path.read_text(encoding="utf-8", errors="ignore")
        for path in sorted(ENGINE_SRC.rglob("*.rs"))
        if path.name not in (OVERLAY, CONTRACT)
    }


def _functions(body: str) -> dict[str, str]:
    """Split a Rust file into function bodies by brace matching.

    Window-based matching was wrong in both directions: it missed a launcher that
    hands its command to a helper, and it could credit a spawn with an apply
    belonging to the next function down.
    """
    functions: dict[str, str] = {}
    for match in re.finditer(r"(?m)^\s*(?:pub(?:\([^)]*\))?\s+)?(?:async\s+)?fn\s+(\w+)", body):
        start = body.find("{", match.end())
        if start == -1:
            continue
        depth, index = 0, start
        while index < len(body):
            if body[index] == "{":
                depth += 1
            elif body[index] == "}":
                depth -= 1
                if depth == 0:
                    break
            index += 1
        functions[match.group(1)] = body[match.start() : index + 1]
    return functions


def _applies(fn_body: str) -> bool:
    return ".apply(" in fn_body or ".apply_to_pairs(" in fn_body or "ManagedIdentity::scrub(" in fn_body


def _enclosing(functions: dict[str, str], body: str, offset: int) -> tuple[str, str] | None:
    best = None
    for name, fn_body in functions.items():
        start = body.find(fn_body)
        if start <= offset < start + len(fn_body):
            if best is None or len(fn_body) < len(best[1]):
                best = (name, fn_body)
    return best


def _console_adapters() -> dict[str, str]:
    """Each provider's Console adapter module, named by the schema itself.

    This is what makes the check per-lane rather than per-provider. Asking only
    "does this provider appear beside a constructor somewhere?" passes when one
    of a provider's launchers routes and the rest do not -- which is the exact
    shape of the bug, since Codex had four launch sites and one of them was
    wrong.
    """
    payload = yaml.safe_load(SCHEMA.read_text(encoding="utf-8"))
    return {
        str(row["provider"]): str(row["console_adapter"])
        for row in payload["providers"]
        if row.get("launch_local") and row.get("console_adapter")
    }


def main() -> int:
    providers = _launchable()
    sources = _sources()
    adapters = _console_adapters()
    findings: list[str] = []

    for provider in providers:
        variant = _variant(provider)
        pattern = re.compile(r"ManagedIdentity::new\(\s*ManagedProvider::%s\b" % re.escape(variant))
        sites = [path for path, text in sources.items() if pattern.search(text)]
        if not sites:
            findings.append(
                f"{provider}: schema says launch_local, but nothing constructs "
                f"ManagedIdentity::new(ManagedProvider::{variant}, ..). "
                f"A launch that claims no identity is the defect this check exists for."
            )
            continue

        # Per-lane: the Console adapter the schema names for this provider must
        # itself claim the identity. One routed launcher must not cover for the
        # rest.
        adapter = adapters.get(provider)
        if adapter:
            adapter_path = ENGINE_SRC / f"{adapter}.rs"
            if adapter_path.exists() and not pattern.search(sources.get(adapter_path, "")):
                findings.append(
                    f"{provider}: schema names {adapter} as its Console adapter, but "
                    f"{adapter}.rs does not claim identity for {provider}. Another "
                    f"launcher doing so does not cover this one."
                )

    # The obligation that actually matters, and the one two earlier versions of
    # this check missed: every place that spawns a provider binary must claim an
    # identity. Deriving the obligation from a list of lanes covered only the
    # lane on the list -- Cursor Helm's entire overlay could be deleted and this
    # check stayed green, because cursor_print.rs was still correct.
    #
    # Not every spawn is a session. `codex --version`, `claude auth status` and
    # the managed-provider trampoline start a process and end; identity would be
    # meaningless on them. That is a judgement, so the code records it: a spawn
    # either applies identity or carries a NO_IDENTITY_MARKER line saying why.
    for path, text in sources.items():
        body = text.split("#[cfg(test)]")[0]
        functions = _functions(body)
        applying = {name for name, fn_body in functions.items() if _applies(fn_body)}
        for match in PROVIDER_SPAWN.finditer(body):
            line = body[: match.start()].count("\n") + 1
            enclosing = _enclosing(functions, body, match.start())
            if enclosing is None:
                continue
            name, fn_body = enclosing
            if _applies(fn_body):
                continue
            # One level of indirection: a launcher may hand the command to a
            # helper that configures the environment. Deeper than that and the
            # site should say so itself.
            if any(f"{helper}(" in fn_body for helper in applying if helper != name):
                continue
            if NO_IDENTITY_MARKER in fn_body:
                continue
            findings.append(
                f"{path.relative_to(ROOT)}:{line}: fn {name} spawns a provider binary "
                f"without claiming an identity. Apply the overlay, or write a "
                f'"{NO_IDENTITY_MARKER}" comment in this function saying why this '
                f"process carries none."
            )

    # Constructing without applying claims nothing. Every construction must reach
    # an applier, or it is decoration that satisfies the check above and changes
    # no process environment.
    construction = re.compile(r"ManagedIdentity::new\([^;]*?\)(?P<tail>[^;]*);", re.S)
    for path, text in sources.items():
        for match in construction.finditer(text):
            if ".apply(" in match.group("tail") or ".apply_to_pairs(" in match.group("tail"):
                continue
            line = text[: match.start()].count("\n") + 1
            findings.append(
                f"{path.relative_to(ROOT)}:{line}: constructs a ManagedIdentity and "
                f"never applies it. A claim that reaches no process environment is "
                f"decoration."
            )

    for path, text in sources.items():
        for key in GUARDED:
            if re.search(r'(?:env::var(?:_os)?|env_string|\.env)\(\s*"' + key + '"', text.split("#[cfg(test)]")[0]):
                findings.append(f"{path.relative_to(ROOT)} uses retired session key {key}")
        for line_number, line in enumerate(text.splitlines(), start=1):
            if line.lstrip().startswith("//"):
                continue
            for key in GUARDED:
                if f'"{key}"' in line and "env_remove" not in line and ".env(" in line:
                    findings.append(
                        f"{path.relative_to(ROOT)}:{line_number}: sets {key} by hand. "
                        f"Route it through ManagedIdentity so every launch site "
                        f"carries the same contract."
                    )

    assets = ROOT / "engine/assets"
    for path in [
        *assets.glob("longhouse-*.ts"),
        assets / "claude-mod/hooks/register.js",
        ROOT / "config/longhouse-antigravity-hook.sh",
        ROOT / "server/zerg/provider_contract/hook_scripts.py",
    ]:
        if not path.name.endswith(".test.ts"):
            for key in GUARDED:
                if key in path.read_text():
                    findings.append(f"{path.relative_to(ROOT)} still uses {key}")

    if findings:
        print("Managed launch identity is not claimed everywhere the schema says it is:\n")
        for finding in findings:
            print(f"  - {finding}")
        print(
            f"\nChecked {len(providers)} launchable providers from "
            f"{SCHEMA.relative_to(ROOT)} against {len(sources)} engine sources."
        )
        return 1

    print(
        f"Managed launch identity: {len(providers)} launchable providers "
        f"({', '.join(providers)}) scrub inherited identity, each in the "
        f"Console adapter the schema names for it, and every construction is applied."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
