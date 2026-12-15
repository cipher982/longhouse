#!/usr/bin/env python3
"""Public docs must not advertise longhouse-server commands the Rust CLI lacks."""

from __future__ import annotations

import re
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
CLI = ROOT / "runtime-host" / "crates" / "longhouse-runtime" / "src" / "cli.rs"
DOCS = ROOT / "web" / "src" / "features" / "marketing" / "docs"
NON_COMMANDS = {"commands"}


def rust_commands() -> set[str]:
    text = CLI.read_text(encoding="utf-8")
    block = re.search(r"pub enum Command \{(.*?)\n\}", text, re.S)
    assert block, "pub enum Command not found in cli.rs"
    names = set()
    for match in re.finditer(r"^\s*([A-Z][A-Za-z0-9]+)\(", block.group(1), re.MULTILINE):
        name = re.sub(r"(?<!^)(?=[A-Z])", "-", match.group(1)).lower()
        names.add(name)
    assert "serve" in names and "embedd" in names, names
    return names


def main() -> int:
    commands = rust_commands()
    paths = [ROOT / "README.md", *sorted(DOCS.glob("*.tsx"))]
    problems: list[str] = []
    for path in paths:
        text = path.read_text(encoding="utf-8")
        for command in sorted(set(re.findall(r"\blonghouse-server ([a-z][a-z0-9-]*)\b", text))):
            if command in NON_COMMANDS:
                continue
            if command not in commands:
                problems.append(f"{path.relative_to(ROOT)}: longhouse-server {command}")
    if problems:
        print("Public docs reference commands missing from the Rust CLI:")
        print("\n".join(f"  - {problem}" for problem in problems))
        return 1
    print(f"public docs CLI contract: {len(commands)} commands checked")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
