"""The shared evidence primitives in zerg/qa/ stay shared.

`_now`, `_sha256` and `_artifact_manifest` were re-typed in 17 modules with
silent divergence -- three spellings of the timestamp, five of the digest, three
of the manifest -- and two of the spellings produced *different evidence bytes*
than their neighbours. They now live once, in `provider_artifacts`. These tests hold that line.
"""

from __future__ import annotations

import ast
import hashlib
import pathlib
import re
from datetime import UTC
from datetime import datetime

import zerg.qa
from zerg.qa.provider_artifacts import artifact_manifest
from zerg.qa.provider_artifacts import now
from zerg.qa.provider_artifacts import sha256_file

QA_DIR = pathlib.Path(zerg.qa.__file__).parent


def _top_level_defs(name: str) -> dict[str, ast.FunctionDef]:
    found = {}
    for path in sorted(QA_DIR.glob("*.py")):
        for node in ast.parse(path.read_text(encoding="utf-8")).body:
            if isinstance(node, ast.FunctionDef) and node.name == name:
                found[path.name] = node
    return found


def test_artifact_manifest_is_defined_exactly_once() -> None:
    assert _top_level_defs("_artifact_manifest") == {}


def test_now_is_defined_exactly_once() -> None:
    assert _top_level_defs("_now") == {}


def test_sha256_is_defined_exactly_once() -> None:
    assert _top_level_defs("_sha256") == {}


def test_shared_now_is_the_z_suffixed_spelling() -> None:
    stamp = now()
    assert stamp.endswith("Z")
    assert "+00:00" not in stamp
    # Round-trips to the instant it claims to be.
    parsed = datetime.fromisoformat(stamp.replace("Z", "+00:00"))
    assert parsed.tzinfo is not None
    assert abs((datetime.now(UTC) - parsed).total_seconds()) < 60


def test_shared_sha256_file_keeps_the_manifest_prefix(tmp_path: pathlib.Path) -> None:
    target = tmp_path / "evidence.bin"
    payload = b"\x00\xff" * 5000
    target.write_bytes(payload)
    assert sha256_file(target) == f"sha256:{hashlib.sha256(payload).hexdigest()}"


def test_shared_sha256_file_streams_large_inputs_identically(tmp_path: pathlib.Path) -> None:
    """The two collapsed spellings differed only in chunked vs whole-file reads."""
    target = tmp_path / "big.bin"
    payload = b"x" * (1024 * 1024 * 2 + 17)  # spans the 1 MiB chunk boundary
    target.write_bytes(payload)
    assert sha256_file(target) == f"sha256:{hashlib.sha256(payload).hexdigest()}"


def test_shared_artifact_manifest_excludes_the_result_envelope(tmp_path: pathlib.Path) -> None:
    (tmp_path / "nested").mkdir()
    (tmp_path / "a.txt").write_bytes(b"hello")
    (tmp_path / "nested" / "b.log").write_bytes(b"world!")
    (tmp_path / "result.json").write_text("{}")

    manifest = artifact_manifest(tmp_path)

    assert [row["path"] for row in manifest] == ["a.txt", "nested/b.log"]
    assert [row["size"] for row in manifest] == [5, 6]
    assert manifest[0]["sha256"] == f"sha256:{hashlib.sha256(b'hello').hexdigest()}"


def test_no_module_reaches_through_to_a_migrated_private() -> None:
    """The reach-through imports these helpers had are gone, not relocated."""
    pattern = re.compile(r"from zerg\.qa\.\w+ import (_now|_artifact_manifest)\b")
    offenders = [path.name for path in QA_DIR.glob("*.py") if pattern.search(path.read_text(encoding="utf-8"))]
    assert offenders == []
