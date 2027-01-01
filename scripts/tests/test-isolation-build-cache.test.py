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
            named = []
            for argument in re.findall(r"\binclude(?:_str|_bytes)?!\(\s*(.{0,200})", source.read_text(), re.DOTALL):
                literal = re.match(r'"([^"]+)"', argument)
                in_package = re.match(r'concat!\(\s*env!\("CARGO_MANIFEST_DIR"\),\s*"/([^"]+)"', argument)
                if in_package:
                    package = next(parent for parent in source.parents if (parent / "Cargo.toml").is_file())
                    named.append(os.path.relpath(package / in_package[1], source.parent))
                elif literal:
                    named.append(literal[1])
                else:
                    assert re.match(r'concat!\(\s*env!\("OUT_DIR"\)', argument), f"{name}: cannot tell what this includes: {argument[:80]}"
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
        build.__globals__["BUILD_CACHE"] = cache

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

        build.__globals__["BUILD_CACHE"] = root / "absent" / "test-builds"
        assert entry(**{"runtime-host/src.rs": "one"}) is None, "only a host with the shared CI disk keeps builds"


def test_two_jobs_can_prune_at_once() -> None:
    with tempfile.TemporaryDirectory() as temp:
        root = Path(temp)
        kept = isolation["RUNTIME_HOST_BUILDS_KEPT"]
        for age in range(kept + 3):
            (root / f"runtime-host-{age}").mkdir()
            os.utime(root / f"runtime-host-{age}", (1000 - age, 1000 - age))
        # The directory is listed, then another job removes this one before its age is read.
        (root / "runtime-host-gone").symlink_to(root / "absent")
        isolation["prune_runtime_host_builds"](root)
        assert sorted(path.name for path in root.iterdir() if path.is_dir()) == sorted(f"runtime-host-{age}" for age in range(kept))


def test_the_kept_compiler_state_is_mains_and_is_dropped_by_two_failures_in_a_row() -> None:
    with tempfile.TemporaryDirectory() as temp:
        state = Path(temp) / "rust-state-test-engine-0123.tar"
        settle = isolation["settle_rust_state"]
        kept: list[Path] = []
        settle.__globals__["keep_rust_state"] = lambda _name, _target, path: kept.append(path)

        def run(**outcome: bool) -> list[Path]:
            kept.clear()
            settle("guest", "test-engine", state, **outcome)
            return list(kept)

        os.environ.pop("LONGHOUSE_KEEP_RUST_STATE", None)
        assert run(given=False, passed=True) == [], "an agent's run must not replace main's state"
        os.environ["LONGHOUSE_KEEP_RUST_STATE"] = "1"
        assert run(given=False, passed=True) == [state]
        state.touch()
        assert run(given=True, passed=True) == [], "fresh state is not written again"
        os.utime(state, (0, 0))
        assert run(given=True, passed=True) == [state]
        run(given=True, passed=False)
        assert state.exists(), "one failure is the commit's own: the next build still starts warm"
        run(given=True, passed=True)
        run(given=True, passed=False)
        assert state.exists(), "a pass in between clears the earlier failure"
        run(given=False, passed=False)
        assert state.exists(), "a failure that did not use the state says nothing about it"
        run(given=True, passed=False)
        assert list(Path(temp).iterdir()) == [], "state that two failing runs in a row used is dropped"


def test_one_job_builds_a_missing_runtime_host_and_the_others_wait() -> None:
    import threading
    import time

    with tempfile.TemporaryDirectory() as temp:
        entry = Path(temp) / "builds" / "runtime-host-0123"
        once = isolation["build_runtime_host_once"]
        builds: list[list[str]] = []

        class Build:
            @staticmethod
            def run(command: list[str], **_kwargs) -> None:
                builds.append(command)
                time.sleep(0.2)
                entry.mkdir()

        once.__globals__["subprocess"] = Build
        jobs = [threading.Thread(target=once, args=(entry,)) for _ in range(4)]
        for job in jobs:
            job.start()
        for job in jobs:
            job.join()
        assert len(builds) == 1 and builds[0][-1] == "ensure-runtime-host-test-bins"


if __name__ == "__main__":
    test_the_kept_compiler_state_is_mains_and_is_dropped_by_two_failures_in_a_row()
    test_one_job_builds_a_missing_runtime_host_and_the_others_wait()
    test_two_jobs_can_prune_at_once()
    test_every_file_the_build_embeds_is_part_of_the_key()
    test_the_key_follows_the_source_and_the_image()
    print("test-isolation build cache: ok")
