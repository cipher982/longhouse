#!/usr/bin/env python3
"""Install the provider CLIs the terminal-truth lane uses at the exact versions in terminal-truth-providers.toml, and verify them.

  terminal_truth_providers.py install --providers codex,pi --root DIR --home DIR [--cache DIR]
  terminal_truth_providers.py verify  --providers codex,pi
  terminal_truth_providers.py list

`install` puts npm packages under ROOT/node_modules/.bin and omp, agy and cursor-agent under HOME/.local/bin. `verify` runs each
binary found on PATH with --version and exits 1 unless the first line is exactly the pinned `reports` value. Standard
library only. Linux x86_64 is the lane's platform (the agy tarball is the Linux one).

`--cache DIR` keeps the installed ROOT and HOME as one archive per (pins file, providers, ROOT, HOME) and unpacks it
instead of installing: the install was 32 seconds to 2.5 minutes of every run and needs three download hosts to be up
(2026-11-13). ROOT and HOME are part of the key because installers may write their own absolute paths, so the lane
installs to a fixed path. `verify` runs after either way. The cache keeps the KEEP_ARCHIVES most recently used archives:
every pin bump and every provider subset is a new key, and keeping them all filled the proof host's disk (26 archives,
54 GB on cube-proof, 2026-12-05). npm's download cache under HOME is not archived (it was 1.4 GB of each one).
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
from pathlib import Path

try:
    import tomllib
except ModuleNotFoundError:  # pragma: no cover - the lane runs Python 3.12
    sys.exit("Python 3.11 or newer is required")

PINS = Path(__file__).with_name("terminal-truth-providers.toml")
KEEP_ARCHIVES = 6  # provider sets in recent use; a prove run installs only the providers its cells need


def load_pins() -> dict[str, dict[str, str]]:
    return tomllib.loads(PINS.read_text())


def select(pins: dict[str, dict[str, str]], names: str) -> list[str]:
    wanted = list(pins) if names == "all" else [n for n in names.split(",") if n]
    unknown = [n for n in wanted if n not in pins]
    if unknown:
        raise SystemExit(f"no pinned version for: {', '.join(unknown)} (pinned: {', '.join(pins)})")
    return wanted


def clean_env(home: Path) -> dict[str, str]:
    """Installers are untrusted network inputs: a disposable HOME and no credentials."""

    env = {"PATH": os.environ.get("PATH", ""), "HOME": str(home), "LANG": "C.UTF-8"}
    env["XDG_CONFIG_HOME"] = str(home / ".config")
    env["XDG_DATA_HOME"] = str(home / ".local" / "share")
    return env


def fetch(url: str, target: Path) -> None:
    """curl, not urllib: omp.sh answers Python's default user agent with 403."""

    subprocess.run(["curl", "-fsSL", "--retry", "3", "-o", str(target), url], check=True)


def install(pins: dict[str, dict[str, str]], names: list[str], root: Path, home: Path) -> None:
    env = clean_env(home)
    bin_dir = home / ".local" / "bin"
    bin_dir.mkdir(parents=True, exist_ok=True)
    root.mkdir(parents=True, exist_ok=True)
    npm = [f"{pins[n]['package']}@{pins[n]['version']}" for n in names if pins[n]["kind"] == "npm"]
    if npm:
        subprocess.run(["npm", "install", "--prefix", str(root), "--no-save", "--save-exact", *npm], check=True, env=env)
    for name in names:
        pin = pins[name]
        if pin["kind"] == "omp":
            with tempfile.TemporaryDirectory() as tmp:
                script = Path(tmp) / "omp-install.sh"
                fetch("https://omp.sh/install", script)
                subprocess.run(["sh", str(script), "--binary", "--ref", f"v{pin['version']}"], check=True, env=env)
        elif pin["kind"] == "agy":
            with tempfile.TemporaryDirectory() as tmp:
                archive = Path(tmp) / "agy.tar.gz"
                fetch(pin["url"], archive)
                digest = hashlib.sha512(archive.read_bytes()).hexdigest()
                if digest != pin["sha512"]:
                    raise SystemExit(f"antigravity {pin['version']}: sha512 {digest[:16]}... does not match the pinned {pin['sha512'][:16]}...")
                with tarfile.open(archive) as tar:
                    member = tar.getmember("antigravity")
                    source = tar.extractfile(member)
                    assert source is not None
                    target = bin_dir / pin["binary"]
                    # Beside it, then renamed over it: a concurrent proof run may be executing the old binary, and
                    # opening a running executable for writing fails with ETXTBSY (cube-proof, 2026-12-08).
                    staging = target.with_name(f".{target.name}.{os.getpid()}")
                    with staging.open("wb") as out:
                        shutil.copyfileobj(source, out)
                    staging.chmod(0o755)
                    os.replace(staging, target)
            # the vendor installer's last step; it absorbs non-fatal exits
            subprocess.run([str(bin_dir / pin["binary"]), "install", "--dir", str(bin_dir)], env=env, check=False)
        elif pin["kind"] == "cursor":
            install_cursor(pin, home)


def install_cursor(pin: dict[str, str], home: Path) -> None:
    """The versioned package https://cursor.com/install fetches, checked against the pinned sha512 and laid out as that
    installer does: HOME/.local/share/cursor-agent/versions/<version>, linked as HOME/.local/bin/cursor-agent. The
    installer itself always takes the newest release, so the lane never runs it."""

    versions = home / ".local" / "share" / "cursor-agent" / "versions"
    versions.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=versions) as tmp:
        archive = Path(tmp) / "agent-cli-package.tar.gz"
        fetch(pin["url"], archive)
        digest = hashlib.sha512(archive.read_bytes()).hexdigest()
        if digest != pin["sha512"]:
            raise SystemExit(f"cursor {pin['version']}: sha512 {digest[:16]}... does not match the pinned {pin['sha512'][:16]}...")
        staging = Path(tmp) / "package"
        staging.mkdir()
        # --strip-components=1, as the vendor installer extracts it (the package's one top directory is dist-package/)
        subprocess.run(["tar", "--strip-components=1", "-xzf", str(archive), "-C", str(staging)], check=True)
        if not (staging / pin["binary"]).is_file():
            raise SystemExit(f"cursor {pin['version']}: the package has no {pin['binary']}")
        final = versions / pin["version"]
        if final.exists():
            shutil.rmtree(final)
        os.replace(staging, final)
    bin_dir = home / ".local" / "bin"
    for name in (pin["binary"], "agent"):
        link = bin_dir / name
        link.unlink(missing_ok=True)
        link.symlink_to(final / pin["binary"])


def cache_key(names: list[str], root: Path, home: Path) -> str:
    material = "\0".join([PINS.read_text(), ",".join(names), str(root), str(home), sys.platform])
    return hashlib.sha256(material.encode()).hexdigest()[:24]


def install_cached(pins: dict[str, dict[str, str]], names: list[str], root: Path, home: Path, cache: Path) -> str:
    """Unpack the archive of this exact install, or install and keep it. Returns "hit" or "miss"."""

    archive = cache / f"providers-{cache_key(names, root, home)}.tar"
    root.mkdir(parents=True, exist_ok=True)
    home.mkdir(parents=True, exist_ok=True)
    if archive.is_file():
        unpacked = subprocess.run(["tar", "-xPf", str(archive)], check=False)
        if unpacked.returncode == 0:
            with contextlib.suppress(OSError):  # a concurrent prune may have removed it after tar finished
                os.utime(archive)  # last use, which prune() keeps by
            return "hit"
        print(f"::warning::could not unpack {archive}; installing", file=sys.stderr)
        for directory in (root, home):
            shutil.rmtree(directory, ignore_errors=True)
    install(pins, names, root, home)
    try:
        cache.mkdir(parents=True, exist_ok=True)
        shutil.rmtree(home / ".npm", ignore_errors=True)  # npm's download cache: nothing runs from it
        staging = archive.with_name(f".{archive.name}.{os.getpid()}")
        # Absolute member names: the archive is only ever unpacked to the paths it was made from (they are in its key).
        subprocess.run(["tar", "-cf", str(staging), "-P", str(root), str(home)], check=True)
        os.replace(staging, archive)  # a reader sees a whole archive or none
        prune(cache, KEEP_ARCHIVES)
    except (OSError, subprocess.CalledProcessError) as exc:
        print(f"::warning::provider install not cached: {exc}", file=sys.stderr)
    return "miss"


def prune(cache: Path, keep: int) -> list[Path]:
    """Delete all but the `keep` most recently used archives; returns what it deleted.

    Deleting an archive another run is unpacking is safe: tar holds it open, and Linux frees an unlinked file only on
    its last close. A run that found the file just before it went gets a failed unpack, which install_cached treats as
    a miss and installs."""

    def last_use(path: Path) -> float:
        try:
            return path.stat().st_mtime
        except FileNotFoundError:
            return 0.0

    archives = sorted(cache.glob("providers-*.tar"), key=last_use, reverse=True)
    for old in archives[keep:]:
        old.unlink(missing_ok=True)
    return archives[keep:]


def first_line(binary: str) -> str:
    path = shutil.which(binary)
    if path is None:
        return "<not installed>"
    out = subprocess.run([path, "--version"], capture_output=True, text=True, timeout=30).stdout.strip()
    return out.splitlines()[0].strip() if out else "<no output>"


def verify(pins: dict[str, dict[str, str]], names: list[str]) -> int:
    bad = 0
    for name in names:
        got = first_line(pins[name]["binary"])
        ok = got == pins[name]["reports"]
        bad += not ok
        print(f"{'ok ' if ok else 'BAD'} {name:<12} pinned {pins[name]['reports']!r:<26} got {got!r}")
    return 1 if bad else 0


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    sub = parser.add_subparsers(dest="command", required=True)
    for name in ("install", "verify"):
        p = sub.add_parser(name)
        p.add_argument("--providers", default="all")
        if name == "install":
            p.add_argument("--root", type=Path, required=True)
            p.add_argument("--home", type=Path, required=True)
            p.add_argument("--cache", type=Path, help="directory that keeps the installed tree between runs")
    sub.add_parser("list")
    args = parser.parse_args(argv)
    pins = load_pins()
    if args.command == "list":
        for name, pin in pins.items():
            print(f"{name}\t{pin['version']}")
        return 0
    names = select(pins, args.providers)
    if args.command == "install":
        if args.cache:
            print(f"provider install cache: {install_cached(pins, names, args.root.resolve(), args.home.resolve(), args.cache)}")
        else:
            install(pins, names, args.root, args.home)
        return 0
    return verify(pins, names)


if __name__ == "__main__":
    raise SystemExit(main())
