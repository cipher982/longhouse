#!/usr/bin/env python3
"""Run portable Longhouse tests in a disposable container, never the host login.

No host mounts, daemon socket, published ports, inherited secrets, or network in
fixture mode. Dependency installation runs separately while building the image.
"""

from __future__ import annotations

import argparse
import contextlib
import hashlib
import io
import json
import math
import os
import re
import runpy
import shutil
import signal
import subprocess
import sys
import tarfile
import tempfile
import time
import uuid
from dataclasses import dataclass
from datetime import datetime
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
LABEL = "ai.longhouse.test-isolation"
OWNER_LABEL = LABEL + ".owner"
DEADLINE_LABEL = LABEL + ".deadline"
OWNER = hashlib.sha256(str(ROOT).encode()).hexdigest()[:20]
# Test selection, public proof metadata, bounded tuning, and artifact destinations.
# Never forward arbitrary Make variables: HOME=..., SHELL=..., MAKEFLAGS=...,
# auth, service URLs, and binary overrides are authority.
OPTIONS = {
    "ARGS",
    "TEST",
    "MODE",
    "FILES",
    "SCENARIOS",
    "SHARD",
    "CARGO_PROFILE",
    "VERBOSE",
    "PYTEST_XDIST_WORKERS",
    "PYTEST_ADDOPTS",
    "PLAYWRIGHT_WORKERS",
    "IOS_TEST_SCHEMES",
    "IOS_TEST_FILTER",
    "PROJECT",
    "PROVIDER",
    "ARTIFACT",
    "EVIDENCE_ROOT",
    "LONGHOUSE_NATIVE_SMOKE_REMOTE",
    "LONGHOUSE_NATIVE_SMOKE_EXPECTED_VERSION",
    "LONGHOUSE_NATIVE_SMOKE_EXPECTED_COMMIT",
    "LONGHOUSE_NATIVE_SMOKE_PREVIOUS_TAG",
}
NATIVE = {
    "test-install",
    "test-ios",
    "test-ios-perf",
    "test-ios-session-open",
    "test-mobile-chat",
    "test-mobile-chat-stress",
    "simlab-run",
    "test-runtime-packaging-macos",
    "menubar-harness",
    "ios-ui-shot",
    "ios-previews",
    "benchmark-ios-transcript",
}
PRIVATE_NATIVE = {"test-mobile-chat-replay", "test-terminal-fidelity-ios"}
LIVE = {
    "test-storage-v2-b2",
    "test-codex-console-warm-canary",
    "test-claude-console-live-canary",
    "test-cursor-console-live-canary",
    "test-opencode-console-live-canary",
    "test-codex-conversation-reset",
    "test-claude-conversation-reset",
    "test-cursor-conversation-reset",
    "test-opencode-conversation-reset",
    "test-antigravity-conversation-reset",
    "test-opencode-console-product-e2e",
    "test-cursor-console-product-e2e",
    "test-console-served-state-e2e",
    "test-cursor-helm-gate0",
    "test-cursor-helm-product-e2e",
    "test-codex-bridge-e2e",
    "test-hooks",
    "test-terminal-fidelity-web",
    "test-terminal-fidelity-gate",
    "hosted-shipper-mixed-bench",
    "render-canary",
    "cohort-journey",
    "qa-live",
    "qa-unmanaged",
    "qa-landing-live",
}
ANONYMOUS_LIVE = {"qa-landing-live"}
# Live targets that may run a caller-supplied engine instead of compiling one:
# the binary from the runtime image under test (.github/actions/hosted-live-qa).
ENGINE_BINARY_TARGETS = {"hosted-shipper-mixed-bench"}
GUEST_ENGINE_BINARY = "/opt/longhouse-engine-under-test"
# The fixture target that runs the previous release's `longhouse` and `longhouse-engine` (downloaded by the host,
# since the guest has no network) against this checkout's server: `make engine-compat`.
PREVIOUS_RELEASE_TARGET = "test-engine-compat"
GUEST_PREVIOUS_RELEASE = "/opt/previous-release"
FIXTURE_SETTINGS = {
    "ARGS",
    "ARTIFACT",
    "EVIDENCE_ROOT",
}
MANIFESTS = (
    "docker/test.dockerfile",
    "package.json",
    "bun.lock",
    "web/package.json",
    "e2e/package.json",
    "server/pyproject.toml",
    "server/uv.lock",
    "engine/Cargo.toml",
    "engine/crates/longhouse-core/Cargo.toml",
    "engine/Cargo.lock",
    ".cargo/config.toml",
    "runtime-host/Cargo.toml",
    "runtime-host/Cargo.lock",
    "runtime-host/.cargo/config.toml",
    "runtime-host/crates/longhouse-catalog-core/Cargo.toml",
    "runtime-host/crates/longhouse-catalogd/Cargo.toml",
    "runtime-host/crates/longhouse-core/Cargo.toml",
    "runtime-host/crates/longhouse-runtime/Cargo.toml",
    "runtime-host/crates/longhouse-pack/Cargo.toml",
    "runtime-host/crates/longhouse-pack/build.rs",
    "runtime-host/crates/longhouse-pack/encoder156/Cargo.toml",
    "runtime-host/crates/longhouse-pack/encoder156/Cargo.lock",
    "runtime-host/crates/longhouse-pack/encoder156/source.rs",
    "runtime-host/crates/longhouse-pack/encoder156/encoder.c",
    "runtime-host/crates/longhouse-search-core/Cargo.toml",
    "runtime-host/crates/longhouse-searchd/Cargo.toml",
)


def command(args: list[str], **kwargs) -> subprocess.CompletedProcess:
    env = dict(kwargs.pop("env", os.environ))
    env.pop("LONGHOUSE_TEST_PULL_TOKEN", None)
    return subprocess.run(args, check=True, env=env, **kwargs)


DOCKER_ENV: dict[str, str] | None = None


def configure_docker(scratch: Path) -> None:
    global DOCKER_ENV
    endpoint = os.environ.get("DOCKER_HOST")
    if not endpoint:
        context_env = dict(os.environ)
        context_env.pop("LONGHOUSE_TEST_PULL_TOKEN", None)
        endpoint = command(
            ["docker", "context", "inspect", "--format", "{{.Endpoints.docker.Host}}"],
            env=context_env,
            capture_output=True,
            text=True,
        ).stdout.strip()
    if not endpoint.startswith("unix://"):
        raise ValueError(
            "isolated tests require a local Docker Unix socket, not a remote daemon"
        )
    config = scratch / "docker-config"
    config.mkdir(mode=0o700)
    config_file = config / "config.json"
    config_file.write_text("{}\n")
    config_file.chmod(0o600)
    # Public image pulls must not invoke the developer's Keychain credential helper.
    DOCKER_ENV = {
        "PATH": os.environ["PATH"],
        "HOME": str(scratch),
        "DOCKER_CONFIG": str(config),
        "DOCKER_HOST": endpoint,
    }


def docker(*args: str, check: bool = True, **kwargs) -> subprocess.CompletedProcess:
    if DOCKER_ENV is None:
        raise RuntimeError("Docker supervisor configuration has not been isolated")
    return subprocess.run(["docker", *args], check=check, env=DOCKER_ENV, **kwargs)

IMAGE_REF_PATTERN = re.compile(
    r"^ghcr\.io/[A-Za-z0-9._-]+(?:/[A-Za-z0-9._-]+)+@sha256:[0-9a-f]{64}$"
)
MANIFEST_LABEL = LABEL + ".manifest-sha256"


@dataclass(frozen=True)
class ImageMetadata:
    image_id: str
    labels: dict[str, str]
    repo_digests: tuple[str, ...]


@dataclass(frozen=True)
class ImagePreparation:
    ref: str
    image_id: str
    seconds: float
    cache: str
    source: str


# `make release` rewrites the project's own version in five manifests. The
# fixture image holds dependencies only (the project is installed editable at
# test time), so a bump must not change its key: it rebuilt both native images,
# ~6 min on the critical path of every release's exact-SHA CI.
OWN_VERSION_LINE = {
    "server/pyproject.toml": re.compile(rb'(?m)^(version = ")[^"\n]*(")'),
    "engine/Cargo.toml": re.compile(rb'(?m)^(version = ")[^"\n]*(")'),
    "server/uv.lock": re.compile(rb'(?m)^(name = "longhouse"\nversion = ")[^"\n]*(")'),
    "engine/Cargo.lock": re.compile(rb'(?m)^(name = "longhouse-engine"\nversion = ")[^"\n]*(")'),
}


def manifest_bytes(name: str) -> bytes:
    data = (ROOT / name).read_bytes()
    pattern = OWN_VERSION_LINE.get(name)
    return pattern.sub(rb"\g<1>0.0.0\g<2>", data, count=1) if pattern else data


def manifest_sha256() -> str:
    digest = hashlib.sha256()
    for name in MANIFESTS:
        digest.update(name.encode())
        digest.update(manifest_bytes(name))
    return digest.hexdigest()


def image_key() -> dict[str, str | list[str]]:
    manifest = manifest_sha256()
    # The producer uses this as the GHCR tag, while the consumer uses the
    # separately supplied immutable digest reference.
    return {"tag": manifest, "manifest_sha256": manifest, "manifests": list(MANIFESTS)}


def image_tag() -> str:
    return "longhouse-test:" + manifest_sha256()


def inspect_image(ref: str) -> ImageMetadata | None:
    inspected = docker(
        "image",
        "inspect",
        ref,
        check=False,
        capture_output=True,
        text=True,
    )
    if inspected.returncode:
        return None
    try:
        payload = json.loads(inspected.stdout)
        image = payload[0]
        config = image["Config"]
        labels = config.get("Labels") or {}
        repo_digests = image.get("RepoDigests") or []
        if not isinstance(labels, dict) or not isinstance(repo_digests, list):
            raise TypeError
        image_id = image["Id"]
        if not isinstance(image_id, str):
            raise TypeError
        return ImageMetadata(
            image_id=image_id,
            labels={str(key): str(value) for key, value in labels.items()},
            repo_digests=tuple(str(value) for value in repo_digests),
        )
    except (IndexError, KeyError, TypeError, ValueError, json.JSONDecodeError) as exc:
        raise RuntimeError(f"Docker returned malformed metadata for image {ref}") from exc


def validate_image_ref(ref: str) -> str:
    if not IMAGE_REF_PATTERN.fullmatch(ref):
        raise ValueError(
            "LONGHOUSE_TEST_IMAGE_REF must be a GHCR image with an immutable sha256 digest"
        )
    return ref


def validate_image(
    ref: str, metadata: ImageMetadata, expected_manifest: str
) -> str:
    if metadata.labels.get(MANIFEST_LABEL) != expected_manifest:
        raise RuntimeError(
            f"image {ref} has the wrong {MANIFEST_LABEL} label; refusing to run it"
        )
    if not re.fullmatch(r"sha256:[0-9a-f]{64}", metadata.image_id):
        raise RuntimeError(f"image {ref} has no valid local image ID")
    if "@" in ref and metadata.repo_digests:
        expected_digest = ref.rsplit("@", 1)[1]
        if not any(value.rsplit("@", 1)[-1] == expected_digest for value in metadata.repo_digests):
            raise RuntimeError(f"image {ref} resolved to a different local manifest")
    return metadata.image_id


def ghcr_login(token: str) -> None:
    username = (
        os.environ.get("LONGHOUSE_TEST_PULL_USER")
        or os.environ.get("GITHUB_ACTOR")
        or "github-actions"
    )
    result = docker(
        "login",
        "ghcr.io",
        "--username",
        username,
        "--password-stdin",
        check=False,
        input=(token + "\n").encode(),
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
    )
    if result.returncode:
        raise RuntimeError("GHCR authentication failed")


def _build_local_test_image(scratch: Path, ref: str, expected_manifest: str) -> None:
    """Build the local test-isolation image from the pinned manifest files."""
    context = scratch / "image"
    for name in MANIFESTS:
        dest = context / name
        dest.parent.mkdir(parents=True, exist_ok=True)
        shutil.copyfile(ROOT / name, dest)
    docker(
        "build",
        "--build-arg",
        f"TEST_MANIFEST_SHA={expected_manifest}",
        "--label",
        f"{LABEL}.image=true",
        # BuildKit does not follow dockerd's own cgroup-parent, so a host that caps its containers names the cgroup here.
        *(["--cgroup-parent", cgroup] if (cgroup := os.environ.get("LONGHOUSE_BUILD_CGROUP")) else []),
        "-f",
        str(context / "docker/test.dockerfile"),
        "-t",
        ref,
        str(context),
    )


def _keep_built_image(scratch: Path, ref: str, manifest: str, tar_path: Path) -> None:
    """Build the image and keep it for the other jobs, beside the one before it."""
    _build_local_test_image(scratch, ref, manifest)
    tmp_tar = tar_path.with_name(f".longhouse-test-{manifest}.{os.getpid()}.tar.tmp")
    try:
        docker("save", "-o", str(tmp_tar), ref)
        os.replace(tmp_tar, tar_path)
    finally:
        tmp_tar.unlink(missing_ok=True)
    tars = sorted(tar_path.parent.glob("longhouse-test-*.tar"), key=lambda p: p.stat().st_mtime, reverse=True)
    for old_tar in tars[2:]:
        old_tar.unlink(missing_ok=True)


def prepare_image(scratch: Path) -> ImagePreparation:
    started = time.monotonic()
    expected_manifest = manifest_sha256()
    configured_ref = os.environ.get("LONGHOUSE_TEST_IMAGE_REF")
    if configured_ref is not None:
        ref = validate_image_ref(configured_ref)
        existing = inspect_image(ref)
        if existing is None:
            token = os.environ.get("LONGHOUSE_TEST_PULL_TOKEN")
            if token:
                ghcr_login(token)
            pulled = docker(
                "pull",
                ref,
                check=False,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                text=True,
            )
            if pulled.returncode:
                # Do not fall back to a local build: the digest is the
                # producer-consumer contract for public fixture jobs.
                raise RuntimeError("immutable GHCR image pull failed")
            existing = inspect_image(ref)
            if existing is None:
                raise RuntimeError("pulled GHCR image is not available locally")
            cache = "miss"
            source = "ghcr-pull"
        else:
            cache = "hit"
            source = "ghcr-cache"
        image_id = validate_image(ref, existing, expected_manifest)
        return ImagePreparation(
            ref=ref,
            image_id=image_id,
            seconds=round(time.monotonic() - started, 3),
            cache=cache,
            source=source,
        )

    ref = image_tag()
    existing = inspect_image(ref)
    if existing is not None and existing.labels.get(MANIFEST_LABEL) == expected_manifest:
        image_id = validate_image(ref, existing, expected_manifest)
        return ImagePreparation(
            ref=ref,
            image_id=image_id,
            seconds=round(time.monotonic() - started, 3),
            cache="hit",
            source="local-cache",
        )

    ci_cache_dir = Path(os.environ.get("LONGHOUSE_CI_IMAGE_CACHE_DIR", "/ci-cache/docker-images"))
    use_ci_cache = ci_cache_dir.parent.is_dir() and os.access(ci_cache_dir.parent, os.W_OK)
    if use_ci_cache:
        import fcntl

        ci_cache_dir.mkdir(parents=True, exist_ok=True)
        tar_path = ci_cache_dir / f"longhouse-test-{expected_manifest}.tar"
        lock_path = ci_cache_dir / f"longhouse-test-{expected_manifest}.lock"

        def load_kept_image() -> ImagePreparation | None:
            if not tar_path.is_file():
                return None
            # `docker load` names the image on stdout, and `--prepare` prints one
            # line there that the workflow reads as the image reference.
            try:
                docker("load", "-i", str(tar_path), stdout=sys.stderr)
            except subprocess.CalledProcessError:
                return None  # A newer image's job pruned it since the check above, or it is damaged.
            existing = inspect_image(ref)
            if existing is None or existing.labels.get(MANIFEST_LABEL) != expected_manifest:
                return None
            return ImagePreparation(
                ref=ref,
                image_id=validate_image(ref, existing, expected_manifest),
                seconds=round(time.monotonic() - started, 3),
                cache="hit",
                source="ci-cache-tar",
            )

        # The lock is for building only: the tar appears complete, in one rename. Under it, the fourteen jobs of
        # a run loaded the image one after another and the last began its tests after 380 s.
        if loaded := load_kept_image():
            return loaded
        with open(lock_path, "w") as lock_file:
            fcntl.flock(lock_file, fcntl.LOCK_EX)
            # Another job may have built it while this one waited. A tar that does not load is replaced.
            if loaded := load_kept_image():
                return loaded
            _keep_built_image(scratch, ref, expected_manifest, tar_path)
    else:
        _build_local_test_image(scratch, ref, expected_manifest)

    existing = inspect_image(ref)
    if existing is None:
        raise RuntimeError("local dependency image build produced no image")
    image_id = validate_image(ref, existing, expected_manifest)
    prune_local_images(keep=ref)
    return ImagePreparation(
        ref=ref,
        image_id=image_id,
        seconds=round(time.monotonic() - started, 3),
        cache="miss",
        source="local-build",
    )


# Every lockfile change mints a new ~6.7 GB image and nothing removed the old
# ones: a day of dependency work left twelve behind and helped fill a laptop
# disk (2026-09-25). A few are kept so sibling worktrees on other branches
# still hit their cache, and nothing recent is removed: a sibling may have
# resolved an image and not started its container yet.
LOCAL_IMAGES_KEPT = 3
LOCAL_IMAGE_MIN_AGE_SECONDS = 2 * 3600


def prune_local_images(keep: str) -> None:
    listed = docker(
        "images",
        "--filter",
        f"label={LABEL}.image=true",
        "--format",
        "{{.Repository}}:{{.Tag}}\t{{.CreatedAt}}",
        check=False,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL,
        text=True,
    )
    if listed.returncode:
        return
    # `docker images` lists newest first.
    rows = [line.split("\t", 1) for line in listed.stdout.splitlines() if "\t" in line]
    refs = [(ref, created) for ref, created in rows if not ref.endswith(":<none>")]
    stale = [(ref, created) for ref, created in refs if ref != keep][LOCAL_IMAGES_KEPT - 1 :]
    now = time.time()
    for stale_ref, created in stale:
        try:
            # e.g. "2026-09-25 13:16:06 -0400 EDT"
            age = now - datetime.strptime(created[:25], "%Y-%m-%d %H:%M:%S %z").timestamp()
        except ValueError:
            continue
        if age < LOCAL_IMAGE_MIN_AGE_SECONDS:
            continue
        # No --force: an image a container still uses stays.
        docker("image", "rm", stale_ref, check=False, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)


def source_archive(scratch: Path) -> Path:
    """Current tracked source plus nonignored additions, not git/config or caches."""
    names = command(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=ROOT,
        stdout=subprocess.PIPE,
    ).stdout
    archive = scratch / "source.tar"

    def container_owner(member: tarfile.TarInfo) -> tarfile.TarInfo:
        member.uid = member.gid = 0
        member.uname = member.gname = "root"
        return member

    with tarfile.open(archive, "w") as output:
        for name in sorted(set(os.fsdecode(n) for n in names.split(b"\0") if n)):
            relative = Path(name)
            if (
                relative.is_absolute()
                or ".." in relative.parts
                or ".git" in relative.parts
            ):
                raise ValueError(f"unsafe source path: {name}")
            # Even accidentally tracked private dotenv files are not test inputs.
            if relative.name == ".env" or (
                relative.name.startswith(".env.")
                and relative.name not in {".env.example", ".env.sample"}
            ):
                continue
            source = ROOT / relative
            if not source.exists() and not source.is_symlink():
                continue
            if source.is_symlink() and not source.resolve().is_relative_to(ROOT):
                raise ValueError(f"source symlink escapes checkout: {name}")
            output.add(source, arcname=name, recursive=False, filter=container_owner)
    return archive


ARTIFACT_OPTIONS = {
    "ARTIFACT",
    "EVIDENCE_ROOT",
    "LONGHOUSE_JOURNEY_OUTPUT",
}


def guest_artifact_path(value: str) -> str:
    if "\x00" in value:
        raise ValueError("artifact path contains NUL")
    path = Path(value)
    guest_root = Path("/work/artifacts")
    if path.is_relative_to(guest_root):
        relative = path.relative_to(guest_root)
    elif path.is_absolute():
        relative = Path(path.name)
    else:
        relative = path
    if ".." in relative.parts or not relative.name:
        raise ValueError("artifact path must name a destination inside its guest root")
    return str(guest_root / relative)


def container_options(options: dict[str, str]) -> dict[str, str]:
    result = dict(options)
    for key in ARTIFACT_OPTIONS:
        if key in result and result[key]:
            result[key] = guest_artifact_path(result[key])
    return result


def make_command(args: argparse.Namespace, options: dict[str, str]) -> list[str]:
    if args.command is not None:
        return list(args.command)
    command = ["make", args.target]
    for key in (
        "ARGS",
        "ARTIFACT",
        "EVIDENCE_ROOT",
    ):
        value = options.get(key)
        if value:
            command.append(f"{key}={value}")
    return command


def test_environment(run_id: str, options: dict[str, str]) -> dict[str, str]:
    home = "/tmp/longhouse-test/home"
    env = {
        "HOME": home,
        "USER": "longhouse-test",
        "LOGNAME": "longhouse-test",
        "XDG_CONFIG_HOME": home + "/.config",
        "XDG_DATA_HOME": home + "/.local/share",
        "XDG_CACHE_HOME": home + "/.cache",
        "XDG_STATE_HOME": home + "/.local/state",
        "TMPDIR": "/tmp/longhouse-test/tmp",
        "LONGHOUSE_TEST_ROOT": "/tmp/longhouse-test",
        "LONGHOUSE_TEST_ISOLATED": "1",
        # Widens only the catalogd client's default RPC deadline (1 s in
        # production); see zerg/catalogd/client.py.
        "LONGHOUSE_TEST_CATALOG_RPC_TIMEOUT_SECONDS": "10",
        "LONGHOUSE_HOME": home + "/.longhouse",
        "CODEX_HOME": home + "/.codex",
        "CLAUDE_CONFIG_DIR": home + "/.claude",
        "CURSOR_CONFIG_DIR": home + "/.cursor",
        "PI_CODING_AGENT_DIR": home + "/.pi/agent",
        "LONGHOUSE_OMP_CONFIG_DIR": home + "/.omp",
        "TESTING": "1",
        "E2E_DB_DIR": "/tmp/longhouse-test/e2e-db",
        "E2E_ARTIFACT_DIR": "/tmp/longhouse-test/artifacts/e2e",
        "PYTHONPATH": "/work/server",
        "AWS_EC2_METADATA_DISABLED": "true",
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_TERMINAL_PROMPT": "0",
        "CI": "1",
        "LONGHOUSE_HISTORICAL_MIN_FREE_BYTES": "0",
        "LONGHOUSE_HISTORICAL_MIN_FREE_RATIO": "0",
        "CARGO_BUILD_JOBS": CONTAINER_CPUS,
        # Native thread pools size themselves from the CPUs the kernel reports, which inside
        # this container is every CPU of the host (64 on a CI node), not --cpus. OpenBLAS
        # starts that many threads in every process that imports numpy, and the server app
        # does: each xdist worker, Runtime Host, catalogd and search child. Tests get their
        # parallelism from workers; one thread per pool also keeps a worker far from
        # --pids-limit (16 workers in this container hit "can't start new thread").
        "OPENBLAS_NUM_THREADS": "1",
        "OMP_NUM_THREADS": "1",
        "MKL_NUM_THREADS": "1",
        # The backend runner sizes its xdist fanout from this, not from the
        # Docker VM's CPU count that the guest can see.
        "LONGHOUSE_TEST_CPUS": CONTAINER_CPUS,
        "LONGHOUSE_DEVICE_ID": f"longhouse-test-{run_id}",
    }
    env.update(options)
    return env


def load_credentials(path: Path) -> dict[str, str]:
    if path.stat().st_mode & 0o077:
        raise ValueError("live credential JSON must be private (chmod 600)")
    data = json.loads(path.read_text())
    if not isinstance(data, dict) or not data:
        raise ValueError("live credential JSON must be a nonempty object")
    allowed = {
        "OPENAI_API_KEY",
        "ANTHROPIC_API_KEY",
        "OPENROUTER_API_KEY",
        "CURSOR_API_KEY",
        "CLAUDE_CODE_OAUTH_TOKEN",
        "LONGHOUSE_MACHINE_TOKEN",
        "CONTROL_PLANE_ADMIN_TOKEN",
        "SMOKE_RUNTIME_TOKEN",
        "SMOKE_BROWSER_SESSION_TOKEN",
        "LONGHOUSE_CANARY_TOKEN",
        "LONGHOUSE_JOURNEY_LEXICAL_QUERY",
        "LONGHOUSE_JOURNEY_RECALL_QUERY",
    }
    if any(
        key not in allowed or not isinstance(value, str) or not value
        for key, value in data.items()
    ):
        raise ValueError(
            "credential JSON accepts only explicit provider, hosted-QA, and journey keys"
        )
    return data


# Backend unit tests put their catalogd databases under /tmp, and on cube that
# is btrfs shared with every other CI job: fsync tails there reached the
# catalog's 1 s RPC deadline and failed a few storage tests on most pushes.
# These lanes test logic, not disk durability, and leave no artifacts in /tmp.
# The runner that owns the Docker daemon sizes the guest; cube's shared DinD
# pods keep the historical 2 CPU / 4 GiB default.
CONTAINER_CPUS = os.environ.get("LONGHOUSE_TEST_CPUS", "2")
# The backend suite runs one xdist worker per CPU, each with its own catalogd,
# catalogd reader and render workers. At 8 CPUs it peaked at 6.4 GiB of an 8 GiB
# guest in 2 s samples (2026-11-30), and the spikes between samples OOM-killed an
# xdist worker or a render worker in two release validations in a row. An unset
# memory limit is 2 GiB per CPU, never below the historical 4 GiB. It is a
# ceiling, not a reservation.
CONTAINER_MEMORY = os.environ.get("LONGHOUSE_TEST_MEMORY") or f"{max(4, 2 * math.ceil(float(CONTAINER_CPUS)))}g"


def size_for_local_daemon() -> None:
    """Size the guest from the Docker daemon when nobody sized it.

    CI and remote.sh set LONGHOUSE_TEST_CPUS. Off CI it was unset, so a local run
    on a 48-CPU workstation got the 2 CPU / 4 GiB shared-pod guest: the backend
    suite ran two xdist workers and the engine compile was OOM-killed at 4 GiB.
    A quarter of the daemon's CPUs (2 to 8) leaves room for several agents
    testing at once; memory is 2 GiB per CPU, never more than a quarter of the
    daemon's memory.
    """
    global CONTAINER_CPUS, CONTAINER_MEMORY
    if os.environ.get("LONGHOUSE_TEST_CPUS") or os.environ.get("CI"):
        return
    info = docker("info", "--format", "{{.NCPU}} {{.MemTotal}}", check=False, capture_output=True, text=True)
    try:
        ncpu, mem_bytes = (int(value) for value in info.stdout.split())
    except ValueError:
        return
    cpus = max(2, min(8, ncpu // 4))
    CONTAINER_CPUS = str(cpus)
    if not os.environ.get("LONGHOUSE_TEST_MEMORY"):
        CONTAINER_MEMORY = f"{max(4, min(2 * cpus, mem_bytes // 4 // 2**30))}g"
# The engine lanes are the same shape: ~1700 Rust tests plus the shipper E2E
# open SQLite databases in tempdirs under /tmp, and on a disk-backed /tmp the
# unit suite ran ~6x slower than the same guest locally. Their tempdirs are
# small; the cap only bounds a runaway, and unused tmpfs costs no memory.
MEMORY_TMP_TARGETS = frozenset(
    {
        "ship-precheck",
        "test",
        "test-backend-single",
        "test-engine",
        "test-engine-single",
        "test-engine-projection-failure",
        "test-shipper-e2e",
        "test-shipper-pipeline",
        "test-runtime-host",
        # A real Runtime Host and catalogd under /tmp: the same fsync tails
        # (catalogd 2 s deadline, 20 s run-end waits) failed this lane about
        # half the time on the shared CI disk.
        "test-managed-launch-lifecycle",
        # The release's broad check runs the backend suite in this guest too.
        # On the build host's disk a catalog commit reached 183 ms p99, and
        # the 520-commit page-read tests passed the 60 s timeout even run
        # alone (10-17 s on tmpfs); v0.1.87 failed validation four times.
        "test-ci",
    }
)


# Lanes that drive a browser. Playwright launches Chromium with
# --disable-dev-shm-usage (Docker's /dev/shm is 64 MB), so Chromium keeps its
# shared-memory segments, like the profile, as mmapped files under TMPDIR. On
# a disk-backed overlay that puts every compositor frame on the disk's write
# path, and on overlay over btrfs the browser never starts: a pool thread sits
# in uninterruptible I/O and the lane hangs until its timeout. TMPDIR holds
# only scratch; the artifacts these lanes keep are under /work/artifacts and
# /tmp/longhouse-test/artifacts, which stay on disk for collection.
BROWSER_TMP_TARGETS = frozenset(
    {
        "qa-oss",
        "test-ios-transcript-stability",
        "test-transcript-stability",
        "test-ui-sweep",
        "test-web-replays",
        "test-web-send-handoff",
        "test-session-replay",
        "test-web-transcript-stability",
    }
)
BROWSER_TMPDIR = "/tmp/longhouse-test/tmp:rw,exec,nosuid,size=2g,mode=1777"


def memory_backed_tmp(target: str) -> list[str]:
    if target.startswith("test-e2e"):
        # Core E2E keeps its logs and traces in /tmp/longhouse-test/artifacts, which are collected after the container
        # stops, so /tmp itself must stay on disk. The databases are scratch: on the shared CI disk a create_device
        # write held the catalogd writer 1.3 s and failed a device-token request (run 43810898738).
        return [
            "--tmpfs",
            "/tmp/longhouse-test/e2e-db:rw,exec,nosuid,size=2g,mode=1777",
            # One Runtime Host per Playwright worker, each with its database here (e2e/tests/fixtures.ts).
            "--tmpfs",
            "/tmp/longhouse-test/workers:rw,exec,nosuid,size=2g,mode=1777",
            "--tmpfs",
            BROWSER_TMPDIR,
            # The roots of the managed launch lifecycle and the projection-failure check in test-e2e-engine, for the
            # reason above.
            "--tmpfs",
            "/tmp/lh:rw,exec,nosuid,size=2g,mode=1777",
        ]
    if target in BROWSER_TMP_TARGETS:
        return ["--tmpfs", BROWSER_TMPDIR]
    if target not in MEMORY_TMP_TARGETS:
        return []
    return ["--tmpfs", "/tmp:rw,exec,nosuid,size=2g,mode=1777"]


# The Runtime Host binaries every server-backed lane compiles first (about 55 s, in eight CI jobs of one run).
# CI's runner pods share a disk, so the first lane to build them keeps them there for the others and for later
# commits: two of three main runs change nothing they are built from.
BUILD_CACHE = Path(os.environ.get("LONGHOUSE_CI_BUILD_CACHE_DIR", "/ci-cache/test-builds"))
RUNTIME_HOST_BUILDS_KEPT = 8
GUEST_RUNTIME_HOST_BUILD = "/work/.build/runtime-host-target/ci-test"
RUNTIME_HOST_BINARIES = ("longhouse-catalogd", "longhouse-searchd", "longhouse-server")
# Everything the build reads outside its image. scripts/tests/test-isolation-build-cache.test.py fails when the
# Rust sources include a file that is not listed here.
RUNTIME_HOST_BUILD_INPUTS = ("runtime-host/", "config/", "schemas/", "server/zerg/config/", "engine/tests/fixtures/", "scripts/build/rustc-parallel.py")


def runtime_host_build(archive: Path, image_id: str) -> Path | None:
    """Where the binaries for this exact source, recipe and image are kept, or None off the CI host."""
    root = BUILD_CACHE
    if not root.parent.is_dir() or not os.access(root.parent, os.W_OK):
        return None
    recipe = re.search(r"^ensure-runtime-host-test-bins:.*?(?=^\S|\Z)", (ROOT / "Makefile").read_text(), re.MULTILINE | re.DOTALL)
    if recipe is None:
        raise RuntimeError("Makefile has no ensure-runtime-host-test-bins recipe to key its build by")
    key = hashlib.sha256(f"{image_id}\0{recipe[0]}\0".encode())
    with tarfile.open(archive) as source:
        for member in source:
            if member.isdir() or not member.name.startswith(RUNTIME_HOST_BUILD_INPUTS):
                continue
            content = source.extractfile(member).read() if member.isfile() else member.linkname.encode()
            key.update(f"{member.name}\0{member.mode:o}\0{len(content)}\0".encode() + content)
    return root / f"runtime-host-{key.hexdigest()}"


def keep_runtime_host_build(name: str, scratch: Path, entry: Path) -> None:
    """Save the binaries a passing guest compiled. A lane that compiled none leaves nothing to save."""
    entry.parent.mkdir(parents=True, exist_ok=True)
    partial = Path(tempfile.mkdtemp(prefix=".partial-", dir=entry.parent))
    packed = scratch / "runtime-host-build.tar"
    try:
        for binary in RUNTIME_HOST_BINARIES:
            # One at a time: in a copy of the whole directory Cargo's hard links to deps/ hold the content.
            with packed.open("wb") as stream:
                found = docker("cp", f"{name}:{GUEST_RUNTIME_HOST_BUILD}/{binary}", "-", check=False, stdout=stream, stderr=subprocess.DEVNULL)
            if found.returncode:
                return
            with tarfile.open(packed) as built, (partial / binary).open("wb") as output:
                member = built.next()
                if member is None or not member.isfile():
                    raise ValueError(f"the guest's {binary} is not a regular file")
                with built.extractfile(member) as data:
                    shutil.copyfileobj(data, output)
        partial.chmod(0o755)
        with contextlib.suppress(OSError):  # Another lane of this run saved the same build first.
            partial.rename(entry)
    finally:
        shutil.rmtree(partial, ignore_errors=True)
        packed.unlink(missing_ok=True)
    prune_runtime_host_builds(entry.parent)


def prune_runtime_host_builds(root: Path) -> None:
    """Keep the most recently used. Another job may be pruning the same directory."""
    used = {}
    for build in root.glob("runtime-host-*"):
        with contextlib.suppress(FileNotFoundError):
            used[build] = build.stat().st_mtime
    for stale in sorted(used, key=used.__getitem__, reverse=True)[RUNTIME_HOST_BUILDS_KEPT:]:
        shutil.rmtree(stale, ignore_errors=True)
        stale.with_name(f".{stale.name}.lock").unlink(missing_ok=True)


# Lanes that need the binaries before anything else. test-e2e-engine is not one: it compiles the engine meanwhile.
RUNTIME_HOST_TARGETS = frozenset({"test-e2e-core", "test-managed-launch-lifecycle", "test-shipper-e2e", "qa-oss"})


def build_runtime_host_once(entry: Path) -> None:
    """The jobs of one run start together: the first builds a missing entry in a guest of its own, the others wait."""
    import fcntl

    if entry.is_dir():
        return
    entry.parent.mkdir(parents=True, exist_ok=True)
    with entry.with_name(f".{entry.name}.lock").open("w") as lock:
        try:
            fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        except BlockingIOError:
            fcntl.flock(lock, fcntl.LOCK_EX)
            return  # Built meanwhile, or it does not compile and this lane's own log should say so.
        if not entry.is_dir():
            subprocess.run([sys.executable, __file__, "--target", "ensure-runtime-host-test-bins"], check=False)


def give_runtime_host_build(name: str, entry: Path) -> None:
    with contextlib.suppress(OSError):
        os.utime(entry)  # First, so another job's pruning does not take it from under the read.
    packed = io.BytesIO()
    with tarfile.open(fileobj=packed, mode="w") as archive:
        for binary in RUNTIME_HOST_BINARIES:
            member = tarfile.TarInfo(binary)
            path = entry / binary
            member.size, member.mode, member.mtime = path.stat().st_size, 0o755, int(time.time())
            with path.open("rb") as data:
                archive.addfile(member, data)
    docker("cp", "-", f"{name}:{GUEST_RUNTIME_HOST_BUILD}", input=packed.getvalue())


# Where rustc leaves what it knows about the last build of our crates. Only that is kept, never cargo's own record of
# what is fresh: every crate still compiles, and rustc reuses only the parts whose inputs it finds unchanged.
RUST_STATE = {
    "test-engine": "/work/.build/cargo-target/ci-test",
    "test-e2e-engine": "/work/.build/cargo-target/ci-test",
    "lint-engine": "/work/.build/cargo-target/ci-test",
    "test-runtime-host": "/work/.build/runtime-host-target/ci-debug",
    "ensure-runtime-host-test-bins": GUEST_RUNTIME_HOST_BUILD,
}
RUST_STATE_REFRESH_SECONDS = 6 * 3600  # Two gigabytes a lane, and a day of commits changes little of it.


def rust_state(target: str) -> Path | None:
    """Where the compiler state of this lane is kept, or None off the CI host. Named for what the image is built from,
    toolchain included: its ID differs between a build and a pull of the same image."""
    if target not in RUST_STATE or not BUILD_CACHE.parent.is_dir() or not os.access(BUILD_CACHE.parent, os.W_OK):
        return None
    return BUILD_CACHE / f"rust-state-{target}-{manifest_sha256()[:16]}.tar"


def settle_rust_state(name: str, target: str, state: Path, *, given: bool, passed: bool) -> None:
    """After a main run: keep the state of a passing build once the kept one has aged, and drop one that two failing
    runs in a row used, in case it is what breaks them. One failure is nearly always the commit's own, and dropping
    the state for it made every build until the next green main start cold (1.5 to 2 minutes instead of 0.5 to 1.5)."""
    if os.environ.get("LONGHOUSE_KEEP_RUST_STATE") != "1":
        return
    failed_before = state.with_suffix(".failed")
    if not passed:
        if given and failed_before.exists():
            state.unlink(missing_ok=True)
            failed_before.unlink(missing_ok=True)
        elif given:
            failed_before.touch()
        return
    failed_before.unlink(missing_ok=True)
    with contextlib.suppress(FileNotFoundError):
        if time.time() - state.stat().st_mtime < RUST_STATE_REFRESH_SECONDS:
            return
    keep_rust_state(name, target, state)


def give_rust_state(name: str, target: str, state: Path) -> bool:
    with contextlib.suppress(FileNotFoundError), state.open("rb") as data:
        return docker("cp", "-", f"{name}:{RUST_STATE[target]}", stdin=data, check=False).returncode == 0
    return False


def keep_rust_state(name: str, target: str, state: Path) -> None:
    """Replace the kept state with this build's. Failing costs the next run time, not its verdict."""
    state.parent.mkdir(parents=True, exist_ok=True)
    partial = state.with_name(f".{state.name}.{os.getpid()}.{uuid.uuid4().hex}")
    try:
        with partial.open("wb") as output:
            saved = docker("cp", f"{name}:{RUST_STATE[target]}/incremental", "-", check=False, stdout=output)
        if saved.returncode == 0:
            partial.rename(state)
            for old in state.parent.glob(f"rust-state-{target}-*"):
                if old != state:
                    old.unlink(missing_ok=True)
    except OSError as error:
        print(f"[test-isolation] compiler state not kept: {error}", file=sys.stderr)
    finally:
        partial.unlink(missing_ok=True)


def collect_artifacts(name: str, scratch: Path, destination: Path) -> None:
    # Never let a guest-created symlink redirect a host receipt write.
    for index, source in enumerate(
        ("/tmp/longhouse-test/artifacts", "/work/artifacts")
    ):
        packed = scratch / f"artifacts-{index}.tar"
        with packed.open("wb") as stream:
            result = docker(
                "cp",
                name + ":" + source + "/.",
                "-",
                check=False,
                stdout=stream,
                stderr=subprocess.DEVNULL,
            )
        if result.returncode:
            continue  # Most unit tests produce no artifacts.
        with tarfile.open(packed) as archive:
            for member in archive:
                relative = Path(member.name)
                if relative.is_absolute() or ".." in relative.parts:
                    raise ValueError("unsafe artifact path returned by test")
                if not member.isfile():
                    continue  # Directories are created below; never export links/devices.
                target = destination / str(index) / relative
                target.parent.mkdir(parents=True, exist_ok=True)
                with archive.extractfile(member) as data, target.open("wb") as output:
                    shutil.copyfileobj(data, output)


def reap_stale_owned_containers(now: float | None = None) -> None:
    """Remove only this worktree's containers whose supervisor deadline passed."""
    listed = docker(
        "ps",
        "--all",
        "--quiet",
        "--filter",
        f"label={LABEL}",
        "--filter",
        f"label={OWNER_LABEL}={OWNER}",
        check=False,
        capture_output=True,
        text=True,
    )
    if listed.returncode:
        return
    current = time.time() if now is None else now
    for container_id in listed.stdout.splitlines():
        inspected = docker(
            "inspect",
            "--format",
            "{{json .}}",
            container_id,
            check=False,
            capture_output=True,
            text=True,
        )
        if inspected.returncode:
            continue
        try:
            payload = json.loads(inspected.stdout)
            labels = payload["Config"]["Labels"] or {}
            deadline = float(labels[DEADLINE_LABEL])
        except (KeyError, TypeError, ValueError, json.JSONDecodeError):
            continue
        if labels.get(OWNER_LABEL) != OWNER or not (0 < deadline <= current):
            continue
        name = str(payload.get("Name") or "").lstrip("/")
        run_id = str(labels.get(LABEL, ""))
        if (
            not re.fullmatch(r"[0-9a-f]{32}", run_id)
            or name != f"longhouse-test-{run_id}"
        ):
            continue
        receipt_dir = ROOT / "artifacts" / "test-isolation" / run_id
        try:
            if payload.get("State", {}).get("Running"):
                docker(
                    "stop",
                    "--time",
                    "5",
                    name,
                    check=False,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
            if receipt_dir.is_dir():
                with tempfile.TemporaryDirectory(prefix="longhouse-stale-") as temp:
                    collect_artifacts(name, Path(temp), receipt_dir / "files")
        finally:
            docker(
                "rm",
                "--force",
                name,
                check=False,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            remaining = docker(
                "ps",
                "--all",
                "--quiet",
                "--filter",
                f"id={container_id}",
                check=False,
                capture_output=True,
                text=True,
            )
            cleaned = remaining.returncode == 0 and not remaining.stdout.strip()
            receipt_path = receipt_dir / "receipt.json"
            if receipt_path.is_file():
                stale_receipt = json.loads(receipt_path.read_text())
                scratch = Path("/tmp") / name
                if stale_receipt.get("scratch_path") == str(scratch):
                    if scratch.is_symlink():
                        raise RuntimeError(f"owned scratch became a symlink: {scratch}")
                    if scratch.exists():
                        shutil.rmtree(scratch)
                    stale_receipt["scratch_removed"] = not scratch.exists()
                stale_receipt["stale_reaped"] = cleaned
                stale_receipt["cleanup"] = cleaned
                receipt_path.write_text(json.dumps(stale_receipt, indent=2) + "\n")
            if not cleaned:
                raise RuntimeError(f"stale owned container cleanup failed: {name}")


def run_container(args: argparse.Namespace, options: dict[str, str]) -> int:
    if shutil.which("docker") is None:
        raise RuntimeError(
            "Docker is required for isolated tests; no host-execution fallback"
        )
    if args.target in LIVE and not args.live:
        raise ValueError(
            f"{args.target} is a live proof. Use --live --image IMAGE --credentials PRIVATE_JSON --target {args.target}; no host-login fallback"
        )
    if args.live and not args.image:
        raise ValueError(
            "live proofs require an explicit provider image; prepare it separately with --prepare"
        )
    if args.live and args.target not in ANONYMOUS_LIVE and not args.credentials:
        raise ValueError(
            f"{args.target} requires explicit private credential JSON; anonymous live targets may omit --credentials"
        )
    if not args.live and (args.image or args.credentials):
        raise ValueError(
            "custom images and credentials require the explicit --live lane"
        )
    if (args.target == PREVIOUS_RELEASE_TARGET) != (args.previous_release is not None):
        raise ValueError(
            f"{PREVIOUS_RELEASE_TARGET} needs --previous-release DIR (the released binaries to test), and nothing else takes it: run `make engine-compat`"
        )
    if args.previous_release is not None:
        if args.live or not args.previous_release.is_dir() or args.previous_release.is_symlink():
            raise ValueError(f"--previous-release {args.previous_release} is not a directory")
        for entry in args.previous_release.iterdir():
            if not entry.is_file() or entry.is_symlink():
                raise ValueError(f"--previous-release holds {entry.name}, which is not a regular file")
    if args.engine_binary is not None:
        if not args.live or args.target not in ENGINE_BINARY_TARGETS:
            raise ValueError(
                f"--engine-binary is accepted only for live {', '.join(sorted(ENGINE_BINARY_TARGETS))}"
            )
        if not args.engine_binary.is_file() or args.engine_binary.is_symlink():
            raise ValueError(f"--engine-binary {args.engine_binary} is not a regular file")
    credentials = load_credentials(args.credentials) if args.credentials else {}
    options = container_options(options)
    run_id = uuid.uuid4().hex
    name = "longhouse-test-" + run_id
    deadline = time.time() + args.timeout + 20
    receipt_dir = ROOT / "artifacts" / "test-isolation" / run_id
    receipt_dir.mkdir(parents=True, mode=0o700)
    configured_image_ref = os.environ.get("LONGHOUSE_TEST_IMAGE_REF")
    image_hint = (
        args.image
        or (configured_image_ref if configured_image_ref is not None else image_tag())
    )
    receipt = {
        "run_id": run_id,
        "container": name,
        "owner": OWNER,
        "deadline": deadline,
        "target": args.target,
        "lane": "live" if args.live else "fixture",
        "network": "bridge" if args.live else "none",
        "cleanup": False,
        "image": image_hint,
        "image_ref": image_hint,
        "image_id": None,
        "image_preparation_seconds": None,
        "image_cache": "explicit" if args.image else "unknown",
        "image_source": (
            "explicit"
            if args.image
            else (
                "ghcr"
                if "LONGHOUSE_TEST_IMAGE_REF" in os.environ
                else "local"
            )
        ),
    }
    options.setdefault("ARTIFACT", f"/work/artifacts/{args.target}.json")
    options.setdefault("EVIDENCE_ROOT", f"/work/artifacts/{args.target}")
    if args.engine_binary is not None:
        with args.engine_binary.open("rb") as binary:
            receipt["engine_binary_sha256"] = hashlib.file_digest(binary, "sha256").hexdigest()
    child = None
    scratch = Path("/tmp") / name
    scratch.mkdir(mode=0o700)
    receipt["scratch_path"] = str(scratch)
    previous_handlers = {}
    interrupted = 0

    def interrupt(signum, _frame):
        nonlocal interrupted
        interrupted = signum
        raise KeyboardInterrupt

    for sig in (signal.SIGINT, signal.SIGTERM):
        previous_handlers[sig] = signal.signal(sig, interrupt)
    try:
        preparation_started = time.monotonic()
        try:
            configure_docker(scratch)
            reap_stale_owned_containers()
            preparation_started = time.monotonic()
            if args.target == "ship-precheck":
                # Opportunistic checks must never turn a push into an image build or pull.
                cached = inspect_image(image_hint)
                if not cached or cached.labels.get(MANIFEST_LABEL) != manifest_sha256():
                    receipt.update(error="fixture image cold", image_cache="miss", exit_code=75)
                    print("[test-isolation] fixture image cold", flush=True)
                    return 75
            if args.image:
                image = args.image
                metadata = inspect_image(image)
                if metadata is None or not re.fullmatch(
                    r"sha256:[0-9a-f]{64}", metadata.image_id
                ):
                    raise RuntimeError(f"image {image} has no valid local image ID")
                receipt["image_id"] = metadata.image_id
                receipt["image_cache"] = "explicit"
                receipt["image_ref"] = image
                receipt["image"] = image
            else:
                preparation = prepare_image(scratch)
                image = preparation.ref
                receipt["image"] = preparation.ref
                receipt["image_ref"] = preparation.ref
                receipt["image_id"] = preparation.image_id
                receipt["image_cache"] = preparation.cache
                receipt["image_source"] = preparation.source
        finally:
            receipt["image_preparation_seconds"] = round(
                time.monotonic() - preparation_started, 3
            )
        archive = source_archive(scratch)
        with archive.open("rb") as source:
            receipt["source_archive_sha256"] = hashlib.file_digest(
                source, "sha256"
            ).hexdigest()
        size_for_local_daemon()
        receipt["cpus"], receipt["memory"] = CONTAINER_CPUS, CONTAINER_MEMORY
        (receipt_dir / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
        env = test_environment(run_id, options)
        env.update(credentials)
        if args.engine_binary is not None:
            env["LONGHOUSE_ENGINE_BIN"] = GUEST_ENGINE_BINARY
        if args.previous_release is not None:
            env["LONGHOUSE_PREVIOUS_RELEASE_DIR"] = GUEST_PREVIOUS_RELEASE
        env["LONGHOUSE_TEST_COMMAND"] = json.dumps(make_command(args, options))
        configuration = io.BytesIO()
        with tarfile.open(fileobj=configuration, mode="w") as archive_config:
            data = json.dumps(env).encode()
            member = tarfile.TarInfo("test-env.json")
            member.size = len(data)
            member.mode = 0o600
            archive_config.addfile(member, io.BytesIO(data))
            with tarfile.open(archive) as snapshot:
                data = (
                    b"\0".join(
                        os.fsencode(member.name)
                        for member in snapshot
                        if not member.isdir()
                    )
                    + b"\0"
                )
            member = tarfile.TarInfo("test-source-files")
            member.size = len(data)
            member.mode = 0o600
            archive_config.addfile(member, io.BytesIO(data))
            if args.engine_binary is not None:
                member = tarfile.TarInfo(Path(GUEST_ENGINE_BINARY).name)
                member.size = args.engine_binary.stat().st_size
                member.mode = 0o755
                with args.engine_binary.open("rb") as binary:
                    archive_config.addfile(member, binary)
            if args.previous_release is not None:
                directory = tarfile.TarInfo(Path(GUEST_PREVIOUS_RELEASE).name)
                directory.type = tarfile.DIRTYPE
                directory.mode = 0o755
                archive_config.addfile(directory)
                for entry in sorted(args.previous_release.iterdir()):
                    member = tarfile.TarInfo(f"{directory.name}/{entry.name}")
                    member.size = entry.stat().st_size
                    member.mode = 0o755
                    with entry.open("rb") as binary:
                        archive_config.addfile(member, binary)
        docker(
            "create",
            "--init",
            "--name",
            name,
            "--label",
            f"{LABEL}={run_id}",
            "--label",
            f"{OWNER_LABEL}={OWNER}",
            "--label",
            f"{DEADLINE_LABEL}={deadline:.6f}",
            "--network",
            receipt["network"],
            "--cap-drop",
            "ALL",
            "--security-opt",
            "no-new-privileges",
            # Threads count. At 1024 test-e2e-engine's four suites, each with servers and some with browsers, now and
            # then ran out ("OS can't spawn worker thread").
            "--pids-limit",
            "8192",
            "--cpus",
            CONTAINER_CPUS,
            "--memory",
            CONTAINER_MEMORY,
            *memory_backed_tmp(args.target),
            "--workdir",
            "/work",
            "--entrypoint",
            "/usr/bin/timeout",
            image,
            "--kill-after=10",
            str(args.timeout),
            "/usr/local/bin/python",
            "/work/scripts/qa/test-container-entry.py",
            stdout=subprocess.DEVNULL,
        )
        # No bind mounts: even symlinks or absolute writes remain in the container.
        with archive.open("rb") as source:
            docker("cp", "-", name + ":/work", stdin=source)
        runtime_host = None if args.image else runtime_host_build(archive, receipt["image_id"])
        if runtime_host is not None and args.target in RUNTIME_HOST_TARGETS:
            build_runtime_host_once(runtime_host)
        runtime_host_ready = runtime_host is not None and runtime_host.is_dir()
        if runtime_host_ready:
            give_runtime_host_build(name, runtime_host)
        receipt["runtime_host_build"] = (
            "none" if runtime_host is None else "hit" if runtime_host_ready else "miss"
        )
        compiler_state = None if args.image else rust_state(args.target)
        started = time.monotonic()
        given = compiler_state is not None and give_rust_state(name, args.target, compiler_state)
        receipt["rust_state"] = "none" if compiler_state is None else "hit" if given else "miss"
        receipt["rust_state_seconds"] = round(time.monotonic() - started, 1)
        # Not /tmp: a tmpfs mounted there at start would hide it.
        docker("cp", "-", name + ":/opt", input=configuration.getvalue())
        configuration.close()
        print(
            f"[test-isolation] image={receipt['image_ref']} "
            f"id={receipt['image_id']} preparation={receipt['image_preparation_seconds']:.3f}s "
            f"cache={receipt['image_cache']} source={receipt['image_source']} "
            f"runtime-host-build={receipt['runtime_host_build']} "
            f"rust-state={receipt['rust_state']} ({receipt['rust_state_seconds']}s)",
            flush=True,
        )
        print(
            f"[test-isolation] {run_id} target={args.target} network={receipt['network']}",
            flush=True,
        )
        child = subprocess.Popen(
            ["docker", "start", "--attach", name],
            env=DOCKER_ENV,
            start_new_session=True,
        )
        try:
            code = child.wait(timeout=args.timeout)
        except subprocess.TimeoutExpired:
            receipt["error"] = "test timeout"
            code = 124
        # The guest's status is the step's verdict. 9e4b16bd0 dropped this
        # return and every containerized CI step passed with failing tests.
        receipt["exit_code"] = code
        if code == 0 and runtime_host is not None and not runtime_host.is_dir():
            keep_runtime_host_build(name, scratch, runtime_host)
        if compiler_state is not None:
            settle_rust_state(name, args.target, compiler_state, given=given, passed=code == 0)
        return code
    except KeyboardInterrupt:
        receipt["exit_code"] = 128 + (interrupted or signal.SIGINT)
        return receipt["exit_code"]
    except (
        ValueError,
        RuntimeError,
        subprocess.CalledProcessError,
        subprocess.TimeoutExpired,
    ) as exc:
        receipt["error"] = str(exc)
        raise
    finally:
        # Exact generated container identity, never ports/process-name matches.
        for sig in previous_handlers:
            signal.signal(sig, signal.SIG_IGN)
        try:
            if DOCKER_ENV is not None:
                exists = docker(
                    "inspect",
                    "--format",
                    "{{.Id}}",
                    name,
                    check=False,
                    capture_output=True,
                    text=True,
                )
                if exists.returncode == 0:
                    docker(
                        "stop",
                        "--time",
                        "5",
                        name,
                        check=False,
                        stdout=subprocess.DEVNULL,
                        stderr=subprocess.DEVNULL,
                    )
                    try:
                        collect_artifacts(name, scratch, receipt_dir / "files")
                    finally:
                        docker("rm", "--force", name, stdout=subprocess.DEVNULL)
                if child is not None:
                    try:
                        child.wait(timeout=10)
                    except subprocess.TimeoutExpired:
                        os.killpg(child.pid, signal.SIGKILL)
                        child.wait()
                remaining = docker(
                    "ps",
                    "--all",
                    "--quiet",
                    "--filter",
                    f"label={LABEL}={run_id}",
                    capture_output=True,
                    text=True,
                )
                receipt["cleanup"] = not bool(remaining.stdout.strip())
            else:
                receipt["cleanup"] = True
        finally:
            shutil.rmtree(scratch)
            receipt["scratch_removed"] = not scratch.exists()
            (receipt_dir / "receipt.json").write_text(
                json.dumps(receipt, indent=2) + "\n"
            )
            for sig, handler in previous_handlers.items():
                signal.signal(sig, handler)
            print(
                f"[test-isolation] receipt: {receipt_dir / 'receipt.json'}", flush=True
            )
        if not receipt["cleanup"]:
            raise RuntimeError(f"owned container cleanup failed: {name}")


def run_native(args: argparse.Namespace, options: dict[str, str]) -> int:
    if args.live or args.credentials or args.image or args.command:
        raise ValueError(
            "native fixture tests cannot receive provider credentials or ad-hoc commands"
        )
    with tempfile.TemporaryDirectory(prefix="longhouse-native-dispatch-") as temp:
        scratch = Path(temp)
        config = scratch / "options.json"
        config.write_text(
            json.dumps(
                {
                    key: value
                    for key, value in options.items()
                    if value
                    and key
                    in {
                        "TEST",
                        "MODE",
                        "SCENARIOS",
                        "CARGO_PROFILE",
                        "VERBOSE",
                        "IOS_TEST_SCHEMES",
                        "IOS_TEST_FILTER",
                        "PROJECT",
                        "LONGHOUSE_NATIVE_SMOKE_REMOTE",
                        "LONGHOUSE_NATIVE_SMOKE_EXPECTED_VERSION",
                        "LONGHOUSE_NATIVE_SMOKE_EXPECTED_COMMIT",
                        "LONGHOUSE_NATIVE_SMOKE_PREVIOUS_TAG",
                    }
                }
            )
        )
        artifacts = ROOT / "artifacts" / "test-isolation" / uuid.uuid4().hex
        native = runpy.run_path(str(ROOT / "scripts/qa/native-test-isolation.py"))
        return native["run"](
            argparse.Namespace(
                target=args.target,
                artifact_dir=artifacts,
                options_json=config,
                timeout=args.timeout,
            )
        )


def remote_requested(args: argparse.Namespace) -> bool:
    """LONGHOUSE_TEST_REMOTE=1 sends fixture lanes to the remote build host.

    A workstation where several agents test at once sets it, so their test
    containers run on the build host and not beside the agents. Live proofs,
    ad-hoc commands and pinned images stay local; CI never forwards.
    """
    return (
        os.environ.get("LONGHOUSE_TEST_REMOTE") == "1"
        and not os.environ.get("CI")
        and not (args.live or args.command or args.image or args.credentials or args.engine_binary or args.previous_release or args.set)
    )


def run_remote(args: argparse.Namespace, options: dict[str, str]) -> int:
    forwarded = dict(options)
    for key in ("LONGHOUSE_TEST_CPUS", "LONGHOUSE_TEST_MEMORY", "PYTEST_XDIST_WORKERS"):
        if os.environ.get(key):
            forwarded[key] = os.environ[key]
    command = [str(ROOT / "scripts/ops/remote.sh"), "run", "--timeout", str(args.timeout + 600)]
    for key, value in sorted(forwarded.items()):
        command += ["--env", f"{key}={value}"]
    command.append(f"make {args.target}")
    print(f"[test-isolation] {args.target}: remote build host (LONGHOUSE_TEST_REMOTE=1)", file=sys.stderr, flush=True)
    return subprocess.call(command, cwd=ROOT)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", default="help")
    parser.add_argument(
        "--prepare",
        action="store_true",
        help="prepare only the credential-free portable dependency image",
    )
    parser.add_argument("--timeout", type=int, default=3600)
    parser.add_argument(
        "--print-image-key",
        action="store_true",
        help="print the producer-consumer dependency image key as JSON",
    )
    parser.add_argument("--live", action="store_true")
    parser.add_argument("--image")
    parser.add_argument("--credentials", type=Path)
    parser.add_argument(
        "--engine-binary",
        type=Path,
        help="live shipper bench only: run this longhouse-engine (the runtime image's own) instead of building one",
    )
    parser.add_argument(
        "--previous-release",
        type=Path,
        help=f"{PREVIOUS_RELEASE_TARGET} only: a directory of the previous release's binaries to run against this checkout's server",
    )
    parser.add_argument(
        "--set",
        action="append",
        default=[],
        metavar="KEY=VALUE",
        help="explicit proof settings; fixture mode accepts only selection/output keys",
    )
    parser.add_argument(
        "--command",
        action="store_true",
        help="remaining arguments are an ad-hoc portable fixture command",
    )
    argv = sys.argv[1:]
    command_index = argv.index("--command") if "--command" in argv else len(argv)
    args = parser.parse_args(argv[:command_index])
    args.command = argv[command_index + 1 :] if command_index < len(argv) else None
    if args.command == []:
        parser.error("--command requires an executable")
    if not re.fullmatch(r"[A-Za-z0-9_-]+", args.target):
        parser.error("target must be a Make target name")
    options = {key: os.environ[key] for key in OPTIONS if key in os.environ}
    for setting in args.set:
        key, separator, value = setting.partition("=")
        if (
            (not args.live and key not in FIXTURE_SETTINGS)
            or not separator
            or key
            not in {
                "ARGS",
                "ARTIFACT",
                "EVIDENCE_ROOT",
                "LONGHOUSE_API_URL",
                "LONGHOUSE_DEVICE_ID",
                "PLAYWRIGHT_BASE_URL",
                "PLAYWRIGHT_API_BASE_URL",
                "CONTROL_PLANE_URL",
                "QA_INSTANCE_SUBDOMAIN",
                "INSTANCE_SUBDOMAIN",
                "CONSOLE_QA_PROVIDER",
                "CONSOLE_QA_CWD",
                "LONGHOUSE_JOURNEY_TARGET_LABEL",
                "LONGHOUSE_JOURNEY_OUTPUT",
            }
        ):
            parser.error(
                "--set requires an explicit allowlisted setting; URLs and credentials require --live"
            )
        options[key] = value
    if args.timeout <= 0:
        parser.error("--timeout must be positive")
    try:
        if args.print_image_key:
            print(json.dumps(image_key(), sort_keys=True))
            return 0
        if args.target in PRIVATE_NATIVE:
            raise ValueError(
                "private-input native proofs require a separately authorized disposable macOS worker; public fixture CI never imports personal transcripts or tokens"
            )
        if args.prepare:
            with tempfile.TemporaryDirectory(prefix="longhouse-test-image-") as temp:
                scratch = Path(temp)
                configure_docker(scratch)
                prepared = prepare_image(scratch)
                print(
                    f"[test-isolation] image={prepared.ref} id={prepared.image_id} "
                    f"preparation={prepared.seconds:.3f}s cache={prepared.cache} "
                    f"source={prepared.source}",
                    file=sys.stderr,
                    flush=True,
                )
                print(prepared.ref)
                return 0
        if args.target == "launch-gate-local":
            args.target = "test-install"
            status = run_native(args, options)
            if status:
                return status
            args.target = "onboarding-funnel"
            return run_container(args, options)
        if args.target in NATIVE or (
            args.target == "test-e2e-onboarding" and sys.platform == "darwin"
        ):
            return run_native(args, options)
        if remote_requested(args):
            return run_remote(args, options)
        return run_container(args, options)
    except (
        ValueError,
        RuntimeError,
        subprocess.CalledProcessError,
        subprocess.TimeoutExpired,
    ) as exc:
        print(f"test-isolation: {exc}", file=sys.stderr)
        return 2


if __name__ == "__main__":
    raise SystemExit(main())
