#!/usr/bin/env python3
"""The kept Runtime Host build is reused only for the source, recipe and image that made it."""

import os
import re
import runpy
import subprocess
import tarfile
import tempfile
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
isolation = runpy.run_path(str(ROOT / "scripts/qa/test-isolation.py"))
INPUTS = isolation["RUNTIME_HOST_BUILD_INPUTS"]


def test_every_file_the_build_embeds_is_part_of_the_key() -> None:
    tracked = subprocess.run(
        ["git", "ls-files", "runtime-host"], cwd=ROOT, check=True, capture_output=True, text=True
    ).stdout.split()
    checked = 0
    for name in tracked:
        source = ROOT / name
        if source.suffix == ".rs":
            named = re.findall(r'include(?:_str|_bytes)?!\(\s*"([^"]+)"', source.read_text())
        elif source.name == "Cargo.toml":
            named = re.findall(r'path\s*=\s*"([^"]+)"', source.read_text())
        else:
            continue
        for relative in named:
            path = os.path.relpath(os.path.normpath(source.parent / relative), ROOT)
            checked += 1
            assert (path + "/").startswith(INPUTS) or path in INPUTS, (
                f"{name} builds from {path}: add it to RUNTIME_HOST_BUILD_INPUTS in scripts/qa/test-isolation.py"
            )
    assert checked, "found nothing the Runtime Host embeds; the pattern above no longer matches"


def test_the_key_follows_the_source_and_the_image() -> None:
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        cache = root / "cache" / "test-builds"
        cache.parent.mkdir()
        build = isolation["runtime_host_build"]
        build.__globals__["RUNTIME_HOST_BUILD_CACHE"] = cache

        def entry(image: str = "sha256:a", **files: str) -> Path:
            archive = root / "source.tar"
            with tarfile.open(archive, "w") as output:
                for name, text in files.items():
                    path = root / "file"
                    path.write_text(text)
                    output.add(path, arcname=name)
            return build(archive, image)

        base = entry(**{"runtime-host/src.rs": "one", "web/app.ts": "one"})
        assert base.parent == cache
        assert base == entry(**{"runtime-host/src.rs": "one", "web/app.ts": "two"}), "an unrelated file changed the key"
        assert base != entry(**{"runtime-host/src.rs": "two", "web/app.ts": "one"})
        assert base != entry(**{"runtime-host/src.rs": "one", "config/tool-tiers.json": "{}"})
        assert base != entry("sha256:b", **{"runtime-host/src.rs": "one"})

        build.__globals__["RUNTIME_HOST_BUILD_CACHE"] = root / "absent" / "test-builds"
        assert entry(**{"runtime-host/src.rs": "one"}) is None, "only a host with the shared CI disk keeps builds"


if __name__ == "__main__":
    test_every_file_the_build_embeds_is_part_of_the_key()
    test_the_key_follows_the_source_and_the_image()
    print("test-isolation build cache: ok")
