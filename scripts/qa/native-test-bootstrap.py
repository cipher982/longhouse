#!/usr/bin/env python3
"""Run native fixture tests only on a native runner: a GitHub-hosted macOS VM or the wisp bench."""

from __future__ import annotations

import argparse
import fcntl
import json
import os
import plistlib
import re
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from pathlib import Path

from test_boundary import boundary_active, create_boundary, native_runner

# Beside the committed bootstrap even when ROOT is a dirty mirror.
sys.path.insert(0, str(Path(__file__).resolve().parents[1] / "ci"))
import select_ios_simulator as select
from select_ios_simulator import RUNNING_SIMULATOR, TEMPLATE_SIMULATOR, WARM_SIMULATOR

ROOT = Path(__file__).resolve().parents[2]
TARGETS = {
    "test-install",
    "test-ios",
    "test-ios-perf",
    "test-ios-session-open",
    "test-mobile-chat",
    "test-mobile-chat-stress",
    "test-runtime-packaging-macos",
    "menubar-harness",
    "simlab-run",
    "test-e2e-onboarding",
    "ios-ui-shot",
    "ios-previews",
    "benchmark-ios-transcript",
}
OPTIONS = {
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


BENCH_LOCK = "/tmp/longhouse-bench.lock"
_bench_lock_handle = None


def hold_bench_lock() -> None:
    """Take the lock `bench.sh` runs under: wisp has 8 GB and one simulator, so one job at a time.

    The lock lasts until this process exits.
    """
    global _bench_lock_handle
    _bench_lock_handle = open(BENCH_LOCK, "a")
    fcntl.flock(_bench_lock_handle, fcntl.LOCK_EX)


# Xcode's build output for the bench runner's iOS targets, kept between jobs: a fresh one recompiled the app and both
# test bundles on every run. One directory per Xcode build (a new Xcode starts again, and the old one is removed), shared
# by every branch: the checkout path is the same for all of them, and Xcode rebuilds what a commit changed. It is started
# again above this size, and run_ios_tests.sh builds once more from nothing when a build in it fails.
DERIVED_DATA_KEEP_BYTES = 30 * 1024**3
XCODE_TARGETS = {"ios-ui-shot", "ios-previews", "benchmark-ios-transcript", "simlab-run"}


def uses_xcode(target: str) -> bool:
    return target.startswith(("test-ios", "test-mobile-chat")) or target in XCODE_TARGETS


def _disk_bytes(path: Path) -> int:
    done = subprocess.run(["du", "-sk", str(path)], capture_output=True, text=True, check=False)
    return int(done.stdout.split()[0]) * 1024 if done.returncode == 0 and done.stdout else 0


def kept_derived_data(runner_temp: Path) -> Path:
    """The bench runner's derived data for this Xcode build, beside the runner's own work directories."""

    version = subprocess.run(["xcodebuild", "-version"], capture_output=True, text=True, check=True).stdout
    match = re.search(r"Build version (\S+)", version)
    if not match:
        raise RuntimeError(f"cannot read the Xcode build from: {version!r}")
    root = runner_temp.parent / "_longhouse-cache" / "ios-derived-data"
    path = root / f"xcode-{match.group(1)}"
    if root.is_dir():
        for other in root.iterdir():
            if other != path:
                print(f"native-test-bootstrap: removing derived data of another Xcode: {other.name}", flush=True)
                shutil.rmtree(other, ignore_errors=True)
    size = _disk_bytes(path) if path.is_dir() else 0
    if size > DERIVED_DATA_KEEP_BYTES:
        print(f"native-test-bootstrap: derived data is {size >> 20} MiB, over the bound; starting again", flush=True)
        shutil.rmtree(path, ignore_errors=True)
        size = 0
    print(f"native-test-bootstrap: derived data {path.name}, {size >> 20} MiB kept", flush=True)
    path.mkdir(parents=True, exist_ok=True)
    return path


# A simulator kept on the bench runner between jobs. A job clones it, so each job still starts
# from the same clean device, and the clone boots in seconds: a new device spent about 88 s on its
# first boot before the first unit test (run 45687712205).
# The simulators live in the runner user's own device set (CoreSimulator ignores the scratch HOME).
#
# The template is booted until the simulator is idle, twice, before it is kept. A template shut
# down right after its first boot left every clone to download and unpack about 1 GB of speech
# assets again (mobileassetd and STExtractionService), with all six cores busy for about four
# minutes after boot, through the unit and UI tests. A clone of a settled template is idle about
# 105 s after boot instead. The name changes when what the template holds changes, so an older
# one is deleted (remove_simulators) and this one is made by the next job.
SETTLE_QUIET_SECONDS = 60
SETTLE_LIMIT_SECONDS = 600

# Simulator launchd jobs each clone starts with disabled. PosterBoard renders the lock screen and
# wallpaper posters (a dozen poster extensions) after every boot: with it off the clone's install
# took about 19 s at boot instead of 29 s, and the simulator was idle about 65 s after boot
# instead of 105. Nothing under test draws the lock screen or wallpaper. Disabling other jobs
# tried at the same time (news, health, home, mail, sleep, maps and others) did not help and made
# SpringBoard retry the missing services in a loop. CoreSimulator keeps this list per device on
# the host, not in the device, so a clone does not inherit it from the template.
SIMULATOR_DISABLED_SERVICES = ("com.apple.PosterBoard",)


# The simulator test-ios leaves booted for the next run. A clone needs about 25 s to boot and then
# keeps all six cores busy for another two minutes, through the unit tests: they took 112 s on it
# and 78 s on a settled one. Each run starts by removing every installed app, with its data, and the
# keychain. Only a run that passed leaves one: a run holds it under another name, which the next run
# deletes, so nothing a failed or killed run left behind reaches the next. Age retires it too.
# A second one for running tests side by side does not pay on wisp's six cores: the UI tests took
# 192 s on two settled simulators and 202 s on one.
WARM_SECONDS = 24 * 3600


def _simctl(*args: str, timeout: int = 600) -> str:
    return subprocess.run(
        ["xcrun", "simctl", *args], capture_output=True, text=True, check=True, timeout=timeout
    ).stdout.strip()


def _launchd_state_dir(udid: str) -> Path:
    return Path("/private/var/tmp") / f"com.apple.CoreSimulator.SimDevice.{udid}"


def _simulator_cpu_percent() -> float:
    """CPU use of every process running from an iOS simulator runtime, in percent of one core."""

    listing = subprocess.run(["ps", "-A", "-o", "%cpu=,comm="], capture_output=True, text=True, check=True).stdout
    return sum(
        float(line.split(None, 1)[0])
        for line in listing.splitlines()
        if "SimulatorRuntime" in line and line.strip()
    )


def _settle(udid: str) -> None:
    """Boot the simulator, wait until its processes have been idle for a minute, and shut it down."""

    _simctl("bootstatus", udid, "-b", timeout=900)
    started = time.monotonic()
    quiet_since = None
    while time.monotonic() - started < SETTLE_LIMIT_SECONDS:
        time.sleep(5)
        if _simulator_cpu_percent() < 25:
            quiet_since = quiet_since or time.monotonic()
            if time.monotonic() - quiet_since >= SETTLE_QUIET_SECONDS:
                break
        else:
            quiet_since = None
    print(
        f"native-test-bootstrap: template boot settled after {time.monotonic() - started:.0f} s"
        + ("" if quiet_since else " (limit reached, still busy)"),
        flush=True,
    )
    _simctl("shutdown", udid)


def _wiped(udid: str) -> None:
    """Remove what the last run installed and stored."""

    listing = subprocess.run(["xcrun", "simctl", "listapps", udid], capture_output=True, check=True, timeout=60).stdout
    # simctl prints an old-style property list, which plistlib does not read.
    apps = json.loads(
        subprocess.run(["plutil", "-convert", "json", "-o", "-", "-"], input=listing, capture_output=True, check=True).stdout
    )
    for bundle_id, app in apps.items():
        if app.get("ApplicationType") == "User":
            _simctl("uninstall", udid, bundle_id, timeout=60)
    _simctl("keychain", udid, "reset", timeout=60)
    _simctl("privacy", udid, "reset", "all", timeout=60)


def warm_simulator(devices: dict, runtime_id: str) -> str | None:
    """The simulator the last run left booted, wiped; None when there is none to trust."""

    for device in devices.get(runtime_id, []):
        if device.get("name") != WARM_SIMULATOR or device.get("state") != "Booted":
            continue
        try:
            # Written when the simulator was cloned.
            if time.time() - (_launchd_state_dir(device["udid"]) / "disabled.plist").stat().st_mtime > WARM_SECONDS:
                return None
            _simctl("rename", device["udid"], RUNNING_SIMULATOR, timeout=60)
            _wiped(device["udid"])
        except (OSError, subprocess.SubprocessError, ValueError) as exc:
            print(f"native-test-bootstrap: the warm simulator cannot be used: {exc}", flush=True)
            return None
        return device["udid"]
    return None


def test_simulator() -> str:
    """The warm simulator, or a clone of the kept template (making it first when needed), as a destination."""

    runtime = select._choose_runtime(select._load_available_runtimes())
    device_type = select._choose_device_type(runtime) if runtime else None
    if runtime is None or device_type is None:
        raise RuntimeError("no iOS simulator runtime or device type to create the template from")
    devices = json.loads(_simctl("list", "devices", "-j"))["devices"]
    if warm := warm_simulator(devices, runtime["identifier"]):
        print(f"native-test-bootstrap: using the simulator the last run left booted: {warm}", flush=True)
        return f"platform=iOS Simulator,id={warm}"
    remove_simulators(dict(os.environ))
    template = None
    for runtime_id, entries in devices.items():
        for device in entries:
            if device.get("name") != TEMPLATE_SIMULATOR:
                continue
            if runtime_id == runtime["identifier"] and device.get("isAvailable") and template is None:
                template = device["udid"]
            else:  # an older runtime's, or a second copy
                _simctl("delete", device["udid"])
    if template is None:
        print("native-test-bootstrap: making the simulator template (two boots until idle)", flush=True)
        template = _simctl("create", TEMPLATE_SIMULATOR, device_type["identifier"], runtime["identifier"])
        try:
            # The second boot finishes what the first one started (another asset download).
            _settle(template)
            _settle(template)
        except BaseException:
            subprocess.run(["xcrun", "simctl", "delete", template], check=False, capture_output=True)
            raise
    clone = _simctl("clone", template, RUNNING_SIMULATOR)
    state = _launchd_state_dir(clone)
    state.mkdir(parents=True, exist_ok=True)
    with open(state / "disabled.plist", "wb") as handle:
        plistlib.dump({label: True for label in SIMULATOR_DISABLED_SERVICES}, handle)
    # xcodebuild boots it when the tests start. Booting it during the build made the build
    # take 108 s instead of 33 (run 45691666834).
    print(
        f"native-test-bootstrap: simulator cloned from the template: {clone}, "
        f"disabled: {', '.join(SIMULATOR_DISABLED_SERVICES)}",
        flush=True,
    )
    return f"platform=iOS Simulator,id={clone}"


def remove_simulators(environment: dict[str, str], *, keep_warm: bool = False) -> None:
    """Shut down and delete every simulator but the kept template, and the warm one when asked."""

    kept = {TEMPLATE_SIMULATOR, WARM_SIMULATOR} if keep_warm else {TEMPLATE_SIMULATOR}
    if not keep_warm:
        subprocess.run(["xcrun", "simctl", "shutdown", "all"], env=environment, check=False, timeout=120, capture_output=True)
    try:
        devices = json.loads(_simctl("list", "devices", "-j", timeout=120))["devices"]
    except (subprocess.SubprocessError, ValueError):
        subprocess.run(["xcrun", "simctl", "delete", "all"], env=environment, check=False, timeout=120, capture_output=True)
        return
    for entries in devices.values():
        for device in entries:
            if device.get("name") not in kept:
                subprocess.run(["xcrun", "simctl", "shutdown", device["udid"]], env=environment, check=False, timeout=120, capture_output=True)
                subprocess.run(
                    ["xcrun", "simctl", "delete", device["udid"]],
                    env=environment, check=False, timeout=120, capture_output=True,
                )
                # CoreSimulator leaves the device's launchd state (the disabled list above, logs) behind.
                shutil.rmtree(_launchd_state_dir(device["udid"]), ignore_errors=True)


def main() -> int:
    global ROOT
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--target", required=True, choices=sorted(TARGETS))
    args = parser.parse_args()
    if not native_runner(args.target) or boundary_active():
        parser.error(
            "native tests require a GitHub-hosted macOS VM or the wisp bench runner; never the developer login"
        )
    direct = os.environ.get("GITHUB_ACTIONS") != "true"
    hosted = not direct and os.environ.get("RUNNER_ENVIRONMENT") == "github-hosted"
    options = json.loads(os.environ.get("NATIVE_OPTIONS_JSON", "{}"))
    if not isinstance(options, dict) or any(
        key not in OPTIONS or not isinstance(value, str)
        for key, value in options.items()
    ):
        parser.error("invalid native fixture options")
    if args.target == "test-install":
        if options.get("MODE") not in (None, ""):
            parser.error("test-install does not support MODE; use installer options")
        if options.get("LONGHOUSE_NATIVE_SMOKE_REMOTE") not in (
            None,
            "",
            "0",
            "1",
        ):
            parser.error("LONGHOUSE_NATIVE_SMOKE_REMOTE must be 0 or 1")
    elif options.get("MODE") not in (
        None,
        "",
        "test",
        "smoke",
        "render-fixtures",
        "render-trust-states",
        "xcuitest",
    ):
        parser.error("live native modes require a separately authorized proof")
    runner_temp = Path(os.environ["RUNNER_TEMP"])
    output = runner_temp / "native-isolation-evidence" / args.target
    output.mkdir(mode=0o700, parents=True)
    def interrupt(signum, _frame):
        raise KeyboardInterrupt

    if direct:
        # A PTY delivers SIGHUP even while waiting for the simulator. Only
        # the lock holder may move the staged tree to Xcode's stable path.
        staging = Path.cwd()
        if staging.parent != Path.home() / "bench" or not re.fullmatch(r"ios-[0-9a-f]{32}", staging.name):
            parser.error("expected a request-scoped Wisp mirror")
        for sig in (signal.SIGTERM, signal.SIGHUP, signal.SIGALRM):
            signal.signal(sig, interrupt)
        signal.alarm(int(os.environ["WISP_TIMEOUT"]))
        try:
            hold_bench_lock()
        except KeyboardInterrupt:
            signal.alarm(0)
            os.chdir(output)
            shutil.rmtree(staging)
            receipt = {"target": args.target, "lane": "wisp-macos", "cleanup": True,
                       "exit_code": 130, "error": "cancelled waiting for Wisp"}
            (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
            return 130
        ROOT = Path.home() / "Library/Caches/longhouse/ios-fixture/source"
        ROOT.parent.mkdir(parents=True, exist_ok=True)
        if ROOT.exists():
            shutil.rmtree(ROOT)
        staging.rename(ROOT)
        os.chdir(ROOT)
    elif not hosted:
        hold_bench_lock()
    # Simlab's agent opens Unix sockets under this root. macOS limits the address to 104 bytes.
    if args.target == "simlab-run":
        scratch = Path(tempfile.mkdtemp(prefix="lhs-", dir="/tmp"))
    else:
        scratch = Path(tempfile.mkdtemp(prefix="longhouse-native-", dir=runner_temp))
    home = scratch / "home"
    environment = {
        "PATH": os.environ["PATH"],
        "HOME": str(home),
        "TMPDIR": str(scratch / "tmp"),
        "USER": "longhouse-test",
        "LOGNAME": "longhouse-test",
        "LANG": "en_US.UTF-8",
        "CI": "1",
        "TESTING": "1",
        "LONGHOUSE_TEST_ISOLATED": "1",
        "LONGHOUSE_TEST_ROOT": str(scratch),
        "LONGHOUSE_HOME": str(home / ".longhouse"),
        "CODEX_HOME": str(home / ".codex"),
        "CLAUDE_CONFIG_DIR": str(home / ".claude"),
        "CURSOR_CONFIG_DIR": str(home / ".cursor"),
        "PI_CODING_AGENT_DIR": str(home / ".pi/agent"),
        "LONGHOUSE_OMP_CONFIG_DIR": str(home / ".omp"),
        "XDG_CONFIG_HOME": str(home / ".config"),
        "XDG_DATA_HOME": str(home / ".local/share"),
        "XDG_CACHE_HOME": str(home / ".cache"),
        "XDG_STATE_HOME": str(home / ".local/state"),
        # Playwright's configs resolve their browser store from the passwd home
        # unless this is set; the install below and the tests must share one
        # store, and it must live in this run's scratch.
        "PLAYWRIGHT_BROWSERS_PATH": str(scratch / "ms-playwright"),
        "E2E_DB_DIR": str(scratch / "e2e-db"),
        "E2E_ARTIFACT_DIR": str(scratch / "artifacts/e2e"),
        "IOS_DERIVED_DATA_PATH": str(scratch / "derived-data"),
        "IOS_RESULTS_DIR": str(scratch / "artifacts/ios"),
        "GIT_CONFIG_NOSYSTEM": "1",
        "GIT_CONFIG_GLOBAL": "/dev/null",
        "GIT_TERMINAL_PROMPT": "0",
        "AWS_EC2_METADATA_DISABLED": "true",
        "LLM_DISABLED": "1",
        "AUTH_DISABLED": "1",
        "RUSTUP_HOME": os.environ.get("RUSTUP_HOME", str(Path.home() / ".rustup")),
        "CARGO_HOME": str(scratch / "cargo"),
        "UV_CACHE_DIR": str(scratch / "uv-cache"),
        # Pin the interpreter for this lane. The hosted macOS image ships a
        # Python newer than the native dependency set supports (PyO3 0.22 caps
        # at 3.13), and uv would otherwise resolve the runner's default - which
        # fails the build before any fixture runs.
        "UV_PYTHON": "3.13",
        "BUN_INSTALL_CACHE_DIR": str(scratch / "bun-cache"),
        **options,
    }
    if args.target == "simlab-run":
        environment["SIM_DERIVED_DATA"] = environment["IOS_DERIVED_DATA_PATH"]
    if args.target == "test-install":
        # Never honor a caller's host path; installer evidence belongs to this run.
        environment["LONGHOUSE_NATIVE_SMOKE_ARTIFACT_DIR"] = str(
            scratch / "artifacts/native-installer"
        )
    if not hosted:
        # A job that a newer push cancels is killed before its `finally` reaches
        # remove_simulators, and its booted simulator (about 260 processes) stays up: four
        # of them used up the runner user's process limit on 2026-12-09. This job holds the
        # bench lock, so no simulator left now belongs to a running job.
        remove_simulators(environment, keep_warm=args.target == "test-ios")
    if not hosted and uses_xcode(args.target):
        cache_anchor = ROOT if direct else runner_temp
        environment["IOS_DERIVED_DATA_PATH"] = str(kept_derived_data(cache_anchor))
        environment["IOS_DERIVED_DATA_KEPT"] = "1"
        if args.target == "test-ios":
            try:
                environment["IOS_DESTINATION"] = test_simulator()
            except (RuntimeError, OSError, subprocess.SubprocessError, ValueError, KeyError) as exc:
                # make test-ios then creates a new simulator, as before the template.
                print(f"::warning::simulator template unavailable, using a new simulator: {exc}", flush=True)
    for key in ("HOME", "TMPDIR", "LONGHOUSE_HOME", "CARGO_HOME"):
        Path(environment[key]).mkdir(parents=True, exist_ok=True)
    boundary_path = None
    child = None
    handlers = {}
    receipt = {
        "target": args.target,
        "source_sha": subprocess.check_output(
            ["git", "rev-parse", "HEAD"], cwd=ROOT, text=True
        ).strip(),
        "lane": "github-standard-macos" if hosted else "wisp-macos",
        "network": "github-hosted" if hosted else "wisp",
        "cleanup": False,
    }

    try:
        signals = [signal.SIGINT, signal.SIGTERM]
        if direct:
            signals.extend([signal.SIGHUP, signal.SIGALRM])
        for sig in signals:
            handlers[sig] = signal.signal(sig, interrupt)
        # Resolve dependencies before setting package managers offline. No provider
        # secrets or login state enter this VM; it is discarded after the job.
        if args.target in {
            "test-mobile-chat",
            "test-mobile-chat-stress",
            "simlab-run",
            "test-e2e-onboarding",
        }:
            subprocess.run(
                ["bun", "install", "--frozen-lockfile"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
        if args.target in {"simlab-run", "test-install", "test-runtime-packaging-macos"}:
            subprocess.run(
                ["cargo", "fetch", "--manifest-path", "engine/Cargo.toml", "--locked"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
        if args.target in {"simlab-run", "test-e2e-onboarding"}:
            # Both lanes build the runtime daemons with cargo offline.
            subprocess.run(
                ["cargo", "fetch", "--manifest-path", "runtime-host/crates/longhouse-pack/encoder156/Cargo.toml", "--locked"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
            subprocess.run(
                ["cargo", "fetch", "--manifest-path", "runtime-host/Cargo.toml", "--locked"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
            subprocess.run(
                ["uv", "sync", "--project", "server", "--frozen", "--extra", "dev"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
        if args.target == "test-e2e-onboarding":
            subprocess.run(
                ["bunx", "playwright", "install", "chromium", "firefox", "webkit"],
                cwd=ROOT / "e2e",
                env=environment,
                check=True,
            )
        if args.target in {"menubar-harness", "test-runtime-packaging-macos"}:
            subprocess.run(
                ["swift", "package", "resolve"],
                cwd=ROOT / "desktop/LonghouseMenuBarHarness",
                env=environment,
                check=True,
            )
        if uses_xcode(args.target):
            subprocess.run(
                ["make", "ios-project"],
                cwd=ROOT,
                env=environment,
                check=True,
            )
            subprocess.run(
                [
                    "xcodebuild",
                    "-resolvePackageDependencies",
                    # Fail instead of re-resolving when project.yml pins and the
                    # committed ios/XcodeHarness/Package.resolved disagree.
                    "-onlyUsePackageVersionsFromResolvedFile",
                    "-project",
                    "ios/XcodeHarness/LonghouseIOS.xcodeproj",
                    "-scheme",
                    "Longhouse",
                    "-derivedDataPath",
                    environment["IOS_DERIVED_DATA_PATH"],
                ],
                cwd=ROOT,
                env=environment,
                check=True,
            )
        environment.update({"CARGO_NET_OFFLINE": "true", "UV_OFFLINE": "1"})
        # The boundary is created only after dependency preparation, immediately
        # before make. An outer Seatbelt sandbox breaks Xcode/SwiftPM's own
        # sandbox during manifest evaluation.
        create_boundary(scratch, environment, target=args.target)
        boundary_path = Path(environment["LONGHOUSE_TEST_BOUNDARY"])
        child = subprocess.Popen(
            ["make", args.target],
            cwd=ROOT,
            env=environment,
            start_new_session=True,
        )
        status = child.wait()
        receipt["exit_code"] = status
        return status
    except KeyboardInterrupt:
        receipt["exit_code"] = 130
        return 130
    finally:
        if direct:
            signal.alarm(0)
        for sig in handlers:
            signal.signal(sig, signal.SIG_IGN)
        if child is not None:
            try:
                os.killpg(child.pid, signal.SIGTERM)
            except ProcessLookupError:
                pass
            try:
                child.wait(timeout=10)
            except subprocess.TimeoutExpired:
                os.killpg(child.pid, signal.SIGKILL)
                child.wait()
            if args.target == "simlab-run":
                # A cancelled make can leave services running in their own process groups.
                subprocess.run([sys.executable, "scripts/qa/simlab.py", "down"], cwd=ROOT, env=environment, check=False)
        # A hosted VM is discarded after the job, which ends every descendant and simulator even
        # on SIGKILL. Wisp is not, so shut down and delete the simulators this run made, which live
        # in the runner user's device set, keeping only the template the next job clones and, after a
        # test-ios that passed, the simulator it used.
        passed = args.target == "test-ios" and receipt.get("exit_code") == 0
        if passed and not hosted:
            subprocess.run(["xcrun", "simctl", "rename", RUNNING_SIMULATOR, WARM_SIMULATOR], check=False, timeout=60, capture_output=True)
        remove_simulators(environment, keep_warm=passed)
        try:
            for name, source in (
                ("native", scratch / "artifacts"),
                ("project", ROOT / "artifacts"),
            ):
                if source.exists():
                    shutil.copytree(
                        source,
                        output / name,
                        symlinks=True,
                        ignore=shutil.ignore_patterns(
                            "swift-build", "xcode-project", "*.app"
                        ),
                    )
        finally:
            shutil.rmtree(scratch)
            if direct:
                os.chdir(output)
                shutil.rmtree(ROOT)
            receipt["boundary_removed"] = (
                boundary_path is None or not boundary_path.exists()
            )
            receipt["cleanup"] = not scratch.exists() and receipt["boundary_removed"]
            (output / "receipt.json").write_text(json.dumps(receipt, indent=2) + "\n")
            for sig, handler in handlers.items():
                signal.signal(sig, handler)


if __name__ == "__main__":
    raise SystemExit(main())
