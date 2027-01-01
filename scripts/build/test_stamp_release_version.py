"""Unit tests for stamp_release_version (run by `make validate-build-scripts`)."""

from __future__ import annotations

import importlib.util
import shutil
from pathlib import Path

import pytest

_HERE = Path(__file__).resolve().parent
ROOT = _HERE.parents[1]
_SPEC = importlib.util.spec_from_file_location("stamp_release_version", _HERE / "stamp_release_version.py")
assert _SPEC is not None and _SPEC.loader is not None
srv = importlib.util.module_from_spec(_SPEC)
_SPEC.loader.exec_module(srv)


@pytest.fixture
def tree(tmp_path: Path) -> Path:
    """A copy of the repo's real manifests."""
    for name in srv.OWN_VERSION:
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
        shutil.copy(ROOT / name, tmp_path / name)
    return tmp_path


def test_the_repo_manifests_agree_on_one_version() -> None:
    assert len(set(srv.current_versions(ROOT).values())) == 1


def test_the_engine_manifest_never_carries_the_release_version() -> None:
    """Cargo hashes it into the engine's crates, so each release recompiled all of them: 48 s on 8 CPUs, against 26 s
    for the same version change through the build identity (2027-01-01). Engine code reads
    env!("LONGHOUSE_BUILD_VERSION")."""
    assert not [name for name in srv.OWN_VERSION if name.startswith("engine/")]
    assert '\nversion = "0.0.0"\n' in (ROOT / "engine/Cargo.toml").read_text()
    readers = [str(path.relative_to(ROOT)) for path in (ROOT / "engine").rglob("*.rs")
               if "target" not in path.parts and "CARGO_PKG_VERSION" in path.read_text(encoding="utf-8")]
    assert readers == [], "these would report 0.0.0"


def test_stamp_moves_every_manifest_and_nothing_else(tree: Path) -> None:
    before = {name: (tree / name).read_text() for name in srv.OWN_VERSION}

    changed = srv.stamp(tree, "v9.8.7")

    assert sorted(changed) == sorted(srv.OWN_VERSION)
    assert set(srv.current_versions(tree).values()) == {"9.8.7"}
    for name, text in before.items():
        after = (tree / name).read_text()
        removed = [line for line in text.splitlines() if line not in after.splitlines()]
        assert len(removed) == 1, (name, removed)  # exactly the one version line
    assert srv.main(["9.8.7", "--root", str(tree), "--check"]) == 0
    assert srv.stamp(tree, "9.8.7") == []  # idempotent


def test_check_names_a_manifest_that_disagrees(tree: Path, capsys: pytest.CaptureFixture[str]) -> None:
    srv.stamp(tree, "1.2.3")
    path = tree / "server/pyproject.toml"
    path.write_text(path.read_text().replace('version = "1.2.3"', 'version = "1.2.2"', 1))

    assert srv.main(["v1.2.3", "--root", str(tree), "--check"]) == 1
    assert "server/pyproject.toml: 1.2.2" in capsys.readouterr().err


@pytest.mark.parametrize("bad", ["1.2", "v1.2.3.4", "latest", ""])
def test_refuses_what_is_not_a_version(tree: Path, bad: str) -> None:
    assert srv.main([bad, "--root", str(tree)]) == 2
    assert srv.stamp(tree, "1.0.0")  # nothing was written by the refused call


def test_a_dependency_pin_is_never_rewritten(tmp_path: Path) -> None:
    for name in srv.OWN_VERSION:
        (tmp_path / name).parent.mkdir(parents=True, exist_ok=True)
    (tmp_path / "server/pyproject.toml").write_text('[project]\nname = "longhouse"\nversion = "0.1.0"\ndependencies = ["x==0.1.0"]\n')
    (tmp_path / "server/uv.lock").write_text('[[package]]\nname = "httpx"\nversion = "0.1.0"\n\n[[package]]\nname = "longhouse"\nversion = "0.1.0"\n')
    (tmp_path / "ios/XcodeHarness/Configs/Version.xcconfig").write_text("MARKETING_VERSION = 0.1.0\nCURRENT_PROJECT_VERSION = 1\n")

    srv.stamp(tmp_path, "0.2.0")

    assert '"x==0.1.0"' in (tmp_path / "server/pyproject.toml").read_text()
    assert 'name = "httpx"\nversion = "0.1.0"' in (tmp_path / "server/uv.lock").read_text()
    assert "CURRENT_PROJECT_VERSION = 1" in (tmp_path / "ios/XcodeHarness/Configs/Version.xcconfig").read_text()
