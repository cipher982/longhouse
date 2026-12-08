from __future__ import annotations

import re
from pathlib import Path

from hatchling.builders.hooks.plugin.interface import BuildHookInterface
from hatchling.metadata.plugin.interface import MetadataHookInterface

STAGED_IDENTITY_REL = "zerg/build_identity.json"
REPOSITORY = "https://github.com/cipher982/longhouse"
# Markdown links and images whose target is a repository path, not a URL or anchor.
_RELATIVE_LINK = re.compile(r"(!?\[[^\]]*\]\()(?![a-z][a-z0-9+.-]*:|#|/)([^)\s]+)\)")


def pypi_readme(text: str) -> str:
    """The repository README with relative links pointed at GitHub, so they work on PyPI."""

    def absolute(match: re.Match[str]) -> str:
        prefix, target = match.group(1), match.group(2)
        base = "https://raw.githubusercontent.com/cipher982/longhouse/main/" if prefix.startswith("!") else f"{REPOSITORY}/blob/main/"
        return f"{prefix}{base}{target})"

    # The machine-read test contracts at the end of the README are not for PyPI readers.
    text = text.split("<!-- readme-test", 1)[0].rstrip() + "\n"
    return _RELATIVE_LINK.sub(absolute, text)


class LonghouseMetadataHook(MetadataHookInterface):
    """PyPI's long description is the repository README (server/README.md outside a checkout)."""

    def update(self, metadata: dict) -> None:
        root = Path(self.root)
        source = root.parent / "README.md"
        if not source.is_file():
            source = root / "README.md"
        metadata["readme"] = {"content-type": "text/markdown", "text": pypi_readme(source.read_text(encoding="utf-8"))}


class LonghouseBuildHook(BuildHookInterface):
    """Custom Hatch hook.

    1. Editable installs get a placeholder for the frontend dist path so
       the package imports cleanly without a prebuilt web bundle.
    2. Any non-editable build (wheel, sdist) demands that
       `server/zerg/build_identity.json` already exists.
       `scripts/build/generate_build_identity.py` must be run first.
       No fallback — missing identity = loud failure.
    """

    def initialize(self, version: str, build_data: dict[str, object]) -> None:
        if version == "editable":
            build_data["force_include_editable"] = {"README.md": "zerg/_frontend_dist/.editable-placeholder"}
            return

        identity_path = Path(self.root) / STAGED_IDENTITY_REL
        if not identity_path.is_file():
            raise RuntimeError(
                f"build identity missing at {identity_path.resolve()}. "
                "Run `python3 scripts/build/generate_build_identity.py` before building "
                "a wheel or sdist. See docs/specs/release-and-build-identity.md."
            )


def get_build_hook() -> type[BuildHookInterface]:
    return LonghouseBuildHook


def get_metadata_hook() -> type[MetadataHookInterface]:
    return LonghouseMetadataHook
