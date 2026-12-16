#!/usr/bin/env python3
"""Self-host release, installer, and docs must agree on the Runtime Host archive."""

from __future__ import annotations

import tomllib
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]


def main() -> int:
    cut_release = (ROOT / "scripts/ops/cut_release.py").read_text(encoding="utf-8")
    release_workflow = (ROOT / ".github/workflows/local-runtime-release.yml").read_text(encoding="utf-8")
    install = (ROOT / "scripts/install.sh").read_text(encoding="utf-8")
    verify = (ROOT / ".github/workflows/verify-release-install.yml").read_text(encoding="utf-8")
    quickstart = (ROOT / "web/src/features/marketing/docs/QuickStartPage.tsx").read_text(encoding="utf-8")
    pyproject = (ROOT / "server/pyproject.toml").read_text(encoding="utf-8")
    pyproject_data = tomllib.loads(pyproject)
    problems: list[str] = []
    upgrade = (ROOT / "scripts/ci/machine_upgrade_test.py").read_text(encoding="utf-8")
    if "zerg.main:app" in upgrade or ".local/bin/longhouse-server" not in upgrade:
        problems.append("machine upgrade test must use the installed Runtime Host")
    if "/api/auth/password" not in upgrade or "LONGHOUSE_PASSWORD" not in upgrade:
        problems.append("machine upgrade test must authenticate to the self-hosted Runtime Host")
    if 'id="react-root"' not in verify or 'id="react-root"' not in (ROOT / "web/index.html").read_text():
        problems.append("release install must check the actual frontend root")
    for obsolete in (
        ".github/workflows/release-wheel.yml",
        ".github/workflows/publish.yml",
        "scripts/qa/check-wheel.py",
        "scripts/qa/test-wheel-package.sh",
        "scripts/qa/wheel-fresh-install-smoke.sh",
        "server/hatch_build.py",
    ):
        if (ROOT / obsolete).exists():
            problems.append(f"obsolete wheel/PyPI artifact returned: {obsolete}")
    if "serve --demo" not in verify or "assert sessions" not in verify:
        problems.append("release install must start the native demo and check for sessions")

    for target in ("linux-x64", "linux-arm64", "darwin-arm64"):
        asset = f"longhouse-runtime-{target}.tar.gz"
        if asset not in cut_release:
            problems.append(f"cut_release.py does not require {asset}")
        if asset not in release_workflow:
            problems.append(f"local-runtime-release.yml does not attach {asset}")
    if "package-runtime-host.sh" not in release_workflow:
        problems.append("local-runtime-release.yml does not use package-runtime-host.sh")
    if 'case "$name" in local-runtime-checksums.txt | *.whl) continue ;; esac' in release_workflow:
        problems.append("local-runtime-release.yml still exempts legacy wheels from the unmatched-asset warning")
    if 'case "$name" in local-runtime-checksums.txt) continue ;; esac' not in release_workflow:
        problems.append("local-runtime-release.yml does not warn about unmatched attached release assets")
    if "longhouse-runtime-${target}.tar.gz" not in install:
        problems.append("install.sh does not fetch the per-target Runtime Host archive")
    if "uv tool install" in install:
        problems.append("install.sh still points at the removed Python wheel")
    if "bash scripts/install.sh" not in verify or "uv tool install" in verify:
        problems.append("verify-release-install.yml does not verify the installer path")
    if "uv tool install" in quickstart:
        problems.append("Quick Start still tells visitors to install the Python wheel")
    if "longhouse-server serve --demo" not in quickstart:
        problems.append("Quick Start does not show the installed Runtime Host demo")
    if "longhouse-server =" in pyproject or "[project.scripts]" in pyproject:
        problems.append("server/pyproject.toml still publishes an installable Python entrypoint")
    if "Private :: Do Not Upload" not in pyproject_data.get("project", {}).get("classifiers", []):
        problems.append("server/pyproject.toml does not mark the local QA package Private :: Do Not Upload")
    if "uv tool install" in (ROOT / "server/README.md").read_text(encoding="utf-8"):
        problems.append("server/README.md still tells readers to install the Python wheel")

    if problems:
        print("Release install contract drifted:")
        print("\n".join(f"  - {problem}" for problem in problems))
        return 1
    print("release install contract: installer, release assets, and docs agree")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
