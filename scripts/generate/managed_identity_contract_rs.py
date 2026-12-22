#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["pyyaml"]
# ///
"""Generate the engine's managed-identity vocabulary from the provider schema.

A managed launch clears the parent's identity and private channels. Providers
that still use environment identity receive the new launch's session and
provider tags. Claude looks up its execution owner by process and native ID.

The schema is the single source for who the providers are. This renders it into
an enum the compiler can enforce, so a provider added to the schema cannot be
silently missing from a match, and the identity key lists live in one place
instead of thirteen.
"""

from __future__ import annotations

import argparse
import sys
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[2]
SCHEMA = ROOT / "schemas" / "managed_providers.yml"
OUTPUT = ROOT / "engine" / "src" / "managed_identity_contract.rs"
PY_OUTPUT = ROOT / "server" / "zerg" / "generated" / "run_exit_authority.py"

# The one hand-written registry in this epic, and it is hand-written because
# there is nothing to derive it from: no schema records which environment
# variables carry session identity, and inferring it from usage would relearn
# each launcher's mistakes as the specification. Adding a key here is the
# deliberate act of saying "this names a session, run, or launch."
#
# A provider process receives these from its own launcher or not at all -- never
# by inheritance from whatever managed session happened to spawn it.
# `LONGHOUSE_SESSION_ID` is retired: it is scrubbed and never set.
NEVER_EXPORTED = [
    "LONGHOUSE_MANAGED_SESSION_ID",
    "LONGHOUSE_MANAGED_PROVIDER",
    "LONGHOUSE_RUN_ID",
    "LONGHOUSE_SESSION_ID",
    "LONGHOUSE_PROVIDER_SESSION_ID",
    "LONGHOUSE_CHANNEL_SESSION_ID",
    "LONGHOUSE_COORDINATION_TOKEN",
    "LONGHOUSE_COORDINATION_TOKEN_FILE",
    "LONGHOUSE_HOOK_TOKEN",
    "LONGHOUSE_CLAUDE_LIVE_SOCKET",
    "LONGHOUSE_CURSOR_LAUNCH_ID",
    "LONGHOUSE_CURSOR_REGISTRATION_READY",
    "LONGHOUSE_PI_HELM_CHANNEL_TOKEN",
    "LONGHOUSE_OMP_HELM_CHANNEL_TOKEN",
]

NEVER_INHERITED = [
    "LONGHOUSE_SESSION_ID",
    "LONGHOUSE_MANAGED_SESSION_ID",
    "LONGHOUSE_MANAGED_PROVIDER",
    "LONGHOUSE_RUN_ID",
    "LONGHOUSE_CHANNEL_SESSION_ID",
    "LONGHOUSE_CHANNEL_CWD",
    "LONGHOUSE_PROVIDER_SESSION_ID",
    "LONGHOUSE_COORDINATION_TOKEN",
    "LONGHOUSE_COORDINATION_TOKEN_FILE",
    "LONGHOUSE_MCP_ROLE",
    "LONGHOUSE_CHANNEL_AUTH_TOKEN",
    "LONGHOUSE_CHANNEL_PARENT_PID",
    "LONGHOUSE_CURSOR_TRANSCRIPT_PATH",
    "OPENCODE_SERVER_USERNAME",
    "OPENCODE_SERVER_PASSWORD",
    "LONGHOUSE_HOOK_URL",
    "LONGHOUSE_HOOK_TOKEN",
    "LONGHOUSE_CLAUDE_LIVE_SOCKET",
    "LONGHOUSE_OWNER_INPUT_ENGINE",
    "LONGHOUSE_CODEX_BRIDGE_TOKEN",
    "LONGHOUSE_PI_HELM_TOKEN",
    "LONGHOUSE_PI_HELM_URL",
    "LONGHOUSE_PI_HELM_CHANNEL_PATH",
    "LONGHOUSE_PI_HELM_CHANNEL_TOKEN",
    "LONGHOUSE_PI_HELM_INITIAL_PROMPT",
    "LONGHOUSE_OMP_HELM_TOKEN",
    "LONGHOUSE_OMP_HELM_URL",
    "LONGHOUSE_OMP_HELM_CHANNEL_PATH",
    "LONGHOUSE_OMP_HELM_CHANNEL_TOKEN",
    "LONGHOUSE_OMP_HELM_INITIAL_PROMPT",
    "LONGHOUSE_OMP_HELM_INITIAL_PROMPT_DELIVERED",
    "LONGHOUSE_PERMISSION_HOOK_ENABLED",
    "LONGHOUSE_LAUNCH_ACTOR",
    "LONGHOUSE_LAUNCH_SURFACE",
    "LONGHOUSE_CURSOR_LAUNCH_ID",
    "LONGHOUSE_CURSOR_REGISTRATION_READY",
    "LONGHOUSE_CURSOR_PRINT_MODE",
    "LONGHOUSE_ANTIGRAVITY_STATE_DIR",
    "LONGHOUSE_ANTIGRAVITY_INBOX_DIR",
    "LONGHOUSE_ANTIGRAVITY_ACP_MODE",
]


def _providers() -> list[str]:
    payload = yaml.safe_load(SCHEMA.read_text(encoding="utf-8"))
    rows = payload.get("providers")
    if not isinstance(rows, list) or not rows:
        raise SystemExit(f"{SCHEMA} must contain a non-empty 'providers' list")
    names = [str(row["provider"]) for row in rows if row.get("launch_local")]
    if not names:
        raise SystemExit(f"{SCHEMA} declares no provider with launch_local: true")
    return sorted(names)


def _run_exit_authority() -> dict[str, tuple[str, str]]:
    """Each launchable provider's (process_role, source) for exact process exit."""

    payload = yaml.safe_load(SCHEMA.read_text(encoding="utf-8"))
    authority: dict[str, tuple[str, str]] = {}
    for row in payload["providers"]:
        if not row.get("launch_local"):
            continue
        name = str(row["provider"])
        entry = row.get("run_exit_authority")
        if not isinstance(entry, dict) or not entry.get("process_role") or not entry.get("source"):
            raise SystemExit(f"{SCHEMA}: provider {name} needs run_exit_authority.process_role and .source")
        authority[name] = (str(entry["process_role"]), str(entry["source"]))
    return authority


def _variant(name: str) -> str:
    return "".join(part.capitalize() for part in name.split("_"))


def render() -> str:
    providers = _providers()
    exit_authority = _run_exit_authority()
    lines = [
        "//! Managed-identity vocabulary, generated from the provider schema.",
        "//!",
        "//! @generated by scripts/generate/managed_identity_contract_rs.py -- DO NOT EDIT.",
        "//! Source: schemas/managed_providers.yml",
        "//! Regenerate with `make generate-managed-identity`.",
        "",
        "#![allow(dead_code)]",
        "",
        "/// A provider Longhouse can launch. One variant per `launch_local` row in",
        "/// the schema, so a provider added there cannot be silently missing from a",
        "/// match arm.",
        "#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]",
        "pub enum ManagedProvider {",
    ]
    for name in providers:
        lines.append(f"    /// `{name}`")
        lines.append(f"    {_variant(name)},")
    lines += [
        "}",
        "",
        "impl ManagedProvider {",
        "    /// The provider name in the owner registry.",
        "    pub const fn as_str(self) -> &'static str {",
        "        match self {",
    ]
    for name in providers:
        lines.append(f'            ManagedProvider::{_variant(name)} => "{name}",')
    lines += [
        "        }",
        "    }",
        "",
        "    /// The execution owner allowed to report this provider's process gone:",
        "    /// `(process_role, source)` on an `exact_process_exit` run fact. The",
        "    /// Runtime Host reads the same schema row and refuses any other pair.",
        "    pub const fn run_exit_authority(self) -> (&'static str, &'static str) {",
        "        match self {",
    ]
    for name in providers:
        role, source = exit_authority[name]
        lines.append(f'            ManagedProvider::{_variant(name)} => ("{role}", "{source}"),')
    lines += [
        "        }",
        "    }",
        "}",
        "",
        "/// Every launchable provider, in schema order.",
        "pub const ALL_MANAGED_PROVIDERS: &[ManagedProvider] = &[",
    ]
    for name in providers:
        lines.append(f"    ManagedProvider::{_variant(name)},")
    lines += [
        "];",
        "",
        "/// Retired names and credentials. Even an explicit overlay cannot export them.",
        "pub const NEVER_EXPORTED_KEYS: &[&str] = &[",
        *[f'    "{key}",' for key in NEVER_EXPORTED],
        "];",
        "",
        "/// Keys a provider process never inherits. The overlay scrubs all of them;",
        "/// a launcher then sets back only the ones it owns.",
        "pub const NEVER_INHERITED_KEYS: &[&str] = &[",
    ]
    for key in NEVER_INHERITED:
        lines.append(f'    "{key}",')
    lines += ["];", ""]
    return "\n".join(lines)


def render_python() -> str:
    lines = [
        "# @generated from schemas/managed_providers.yml by scripts/generate/managed_identity_contract_rs.py -- do not edit by hand.",
        "# Run: make generate-managed-identity",
        '"""Each provider\'s execution owner for exact process-exit run evidence.',
        "",
        "The engine stamps (process_role, source) from the same schema row, so the",
        "Runtime Host and the engine cannot name different owners.",
        '"""',
        "",
        "RUN_EXIT_AUTHORITY: dict[str, tuple[str, str]] = {",
    ]
    for name, (role, source) in sorted(_run_exit_authority().items()):
        lines.append(f'    "{name}": ("{role}", "{source}"),')
    lines += ["}", ""]
    return "\n".join(lines)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check", action="store_true", help="fail if the generated file is stale"
    )
    args = parser.parse_args()
    outputs = {OUTPUT: render(), PY_OUTPUT: render_python()}
    if args.check:
        stale = [path for path, rendered in outputs.items() if (path.read_text(encoding="utf-8") if path.exists() else "") != rendered]
        for path in stale:
            print(f"{path} is stale. Run `make generate-managed-identity`.", file=sys.stderr)
        return 1 if stale else 0
    for path, rendered in outputs.items():
        path.write_text(rendered, encoding="utf-8")
        print(f"Wrote {path}")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
