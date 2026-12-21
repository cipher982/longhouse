#!/usr/bin/env python3
"""Self-update of the Machine Agent on a fresh GitHub runner (verify-machine-upgrade.yml).

Installs the previous stable release with the real scripts/install.sh, enrolls the machine against a real local
Runtime Host, starts the engine under its real supervisor (launchd on macOS, systemd --user on Linux), points
update-control.json at the target release, and lets the daemon's own first update tick do the rest: download,
checksum verify, swap, exit, supervisor restart. Then it asserts the machine came back on the target version and still
ships a fixture session. No provider CLI runs; the "session" is a transcript file from the integration fixtures.

It changes the user's service, HOME and PATH state, so it refuses to run anywhere but a GitHub-hosted runner.

  machine_upgrade_test.py --to-tag vX.Y.Z [--from-tag vA.B.C|auto] [--follow-channel] --receipt FILE --evidence-dir DIR

--follow-channel leaves the target unpinned so the engine resolves it itself through the candidate channel (the
release list, prereleases included); without it update-control.json also pins the target, which is what a re-run
against an old tag needs.

Exit 0 and receipt result "passed" only when every assertion held.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import os
import platform
import re
import secrets
import shutil
import signal
import socket
import subprocess
import sys
import time
import urllib.error
import urllib.request
from pathlib import Path
from typing import Any
from uuid import uuid4

ROOT = Path(__file__).resolve().parents[2]
REPO = "cipher982/longhouse"
STABLE_TAG = re.compile(r"^v(\d+)\.(\d+)\.(\d+)$")
LABEL = "com.longhouse.shipper"
UNIT = "longhouse-shipper"
FIXTURE = ROOT / "server/tests/integration/fixtures/1dd6c481-7d7b-498a-b492-c33c917889b9.jsonl"
FIXTURE_ID = "1dd6c481-7d7b-498a-b492-c33c917889b9"
EXITED_FOR_UPDATE = "installed native update; exiting so the supervisor restarts on the new binary"
UPDATE_DEADLINE = 420.0
# The candidate channel resolves its target through GitHub's unauthenticated REST API, whose allowance (60 an hour) is
# per address. Hosted runners share addresses, so a runner can start with none left: the v0.1.99 macOS check got a 403
# on the engine's first look (2026-12-09), and an installed release older than the retry backoff then waits six hours.
# The wait covers GitHub's whole hour: refusing a longer one cost v0.1.108 its promotion (2026-12-19), since a failed
# check waits for a person or the next release. verify-machine-upgrade.yml's job timeout leaves room for it.
RATE_LIMIT_URL = "https://api.github.com/rate_limit"  # reading it spends no allowance
API_ALLOWANCE_NEEDED = 3
API_ALLOWANCE_MAX_WAIT = 61 * 60.0


class Failed(Exception):
    pass


def log(message: str) -> None:
    print(f"[upgrade-test] {message}", flush=True)


def version_key(tag: str) -> tuple[int, int, int]:
    match = STABLE_TAG.match("v" + tag.lstrip("v"))
    if not match:
        raise Failed(f"{tag!r} is not a release version")
    return int(match[1]), int(match[2]), int(match[3])


def platform_facts() -> dict[str, str]:
    system = platform.system()
    machine = platform.machine().lower()
    if system == "Darwin" and machine in ("arm64", "aarch64"):
        return {"platform": "macos", "target": "darwin-arm64", "supervisor": "launchd"}
    if system == "Linux" and machine in ("x86_64", "amd64"):
        return {"platform": "linux", "target": "linux-x64", "supervisor": "systemd"}
    raise Failed(f"no native release for {system} {machine}")


def run(
    cmd: list[str],
    *,
    env: dict[str, str] | None = None,
    cwd: Path | None = None,
    timeout: float = 300,
    check: bool = True,
) -> subprocess.CompletedProcess[str]:
    done = subprocess.run(cmd, env=env, cwd=cwd, capture_output=True, text=True, timeout=timeout)
    if check and done.returncode != 0:
        raise Failed(f"{' '.join(cmd[:4])} exited {done.returncode}\n{done.stdout[-2000:]}\n{done.stderr[-2000:]}")
    return done


def gh_json(*args: str) -> Any:
    return json.loads(run(["gh", *args]).stdout)


# --- the plan ----------------------------------------------------------------------------------------------------


def resolve_from_tag(to_tag: str, requested: str) -> str:
    """The previous stable release: the newest non-prerelease older than the target."""
    if requested and requested != "auto":
        return "v" + requested.lstrip("v")
    releases = gh_json(
        "release",
        "list",
        "-R",
        REPO,
        "--exclude-drafts",
        "--exclude-pre-releases",
        "--limit",
        "30",
        "--json",
        "tagName",
    )
    older = [r["tagName"] for r in releases if STABLE_TAG.match(r["tagName"]) and version_key(r["tagName"]) < version_key(to_tag)]
    if not older:
        raise Failed(f"no stable release older than {to_tag}")
    return max(older, key=version_key)


def sha256_file(path: Path) -> str:
    digest = hashlib.sha256()
    with path.open("rb") as handle:
        for chunk in iter(lambda: handle.read(1 << 20), b""):
            digest.update(chunk)
    return digest.hexdigest()


def published_checksums(tag: str) -> dict[str, str]:
    url = f"https://github.com/{REPO}/releases/download/{tag}/local-runtime-checksums.txt"
    with urllib.request.urlopen(url, timeout=60) as response:  # noqa: S310 - fixed public release URL
        text = response.read().decode()
    manifest = {}
    for line in text.splitlines():
        parts = line.split()
        if len(parts) == 2:
            manifest[parts[1].lstrip("*")] = parts[0]
    return manifest


# --- a real Runtime Host -----------------------------------------------------------------------------------------


class RuntimeHost:
    def __init__(self, evidence: Path) -> None:
        with socket.socket() as sock:
            sock.bind(("127.0.0.1", 0))
            self.port = sock.getsockname()[1]
        self.url = f"http://127.0.0.1:{self.port}"
        self.dir = evidence / "runtime-host"
        self.dir.mkdir(parents=True)
        self.proc: subprocess.Popen[bytes] | None = None
        self.token = ""

    def start(self, tag: str) -> None:
        # Install the candidate in a different home from the machine being upgraded.
        home = self.dir.resolve()
        env = {
            **os.environ,
            "HOME": str(home),
            "PATH": f"{home}/.local/bin:{os.environ['PATH']}",
            "LONGHOUSE_DATA_DIR": str(home / "data"),
            "LONGHOUSE_INSTALL_VERSION": tag,
            "LONGHOUSE_MACOS_APP_INSTALL_DIR": str(home / "Applications"),
            "LONGHOUSE_TELEMETRY": "0",
        }
        installer = home / "install.sh"
        sha = gh_json("api", f"repos/{REPO}/commits/{tag}")["sha"]
        run(["curl", "-fsSL", "--retry", "3", f"https://raw.githubusercontent.com/{REPO}/{sha}/scripts/install.sh", "-o", str(installer)])
        run(["bash", str(installer)], env=env, timeout=600)
        env["LONGHOUSE_PASSWORD"] = secrets.token_urlsafe(32)
        out = (home / "output.log").open("wb")
        self.proc = subprocess.Popen(
            [
                str(home / ".local/bin/longhouse-server"),
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                str(self.port),
            ],
            cwd=home,
            env=env,
            stdout=out,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        deadline = time.monotonic() + 240
        while time.monotonic() < deadline:
            if self.proc.poll() is not None:
                raise Failed("the Runtime Host exited during startup\n" + self.output_tail())
            try:
                with urllib.request.urlopen(f"{self.url}/api/readyz", timeout=2) as response:  # noqa: S310
                    if response.status == 200:
                        break
            except (OSError, urllib.error.URLError):
                time.sleep(0.5)
        else:
            raise Failed("the Runtime Host was not ready in time\n" + self.output_tail())

        def post(path: str, body: dict[str, str], bearer: str = "") -> dict[str, Any]:
            headers = {"Content-Type": "application/json"}
            if bearer:
                headers["Authorization"] = f"Bearer {bearer}"
            request = urllib.request.Request(self.url + path, data=json.dumps(body).encode(), headers=headers)
            with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310
                return json.load(response)

        login = post("/api/auth/password", {"password": env["LONGHOUSE_PASSWORD"]})
        self.token = post("/api/devices/tokens", {"device_id": "upgrade-test"}, login["token"])["token"]
        if not self.token.startswith("zdt_"):
            raise Failed("the Runtime Host did not mint a device token")

    def get(self, path: str) -> tuple[int, Any]:
        request = urllib.request.Request(self.url + path, headers={"X-Agents-Token": self.token})
        try:
            with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310
                return response.status, json.load(response)
        except urllib.error.HTTPError as error:
            return error.code, None
        except (OSError, ValueError):
            return 0, None

    def output_tail(self) -> str:
        path = self.dir / "output.log"
        return path.read_text(errors="replace")[-3000:] if path.exists() else ""

    def stop(self) -> None:
        if self.proc and self.proc.poll() is None:
            for sig in (signal.SIGTERM, signal.SIGKILL):
                try:
                    os.killpg(self.proc.pid, sig)
                except ProcessLookupError:
                    break
                try:
                    self.proc.wait(timeout=10)
                    break
                except subprocess.TimeoutExpired:
                    continue


# --- the machine under test --------------------------------------------------------------------------------------


class Machine:
    def __init__(self, facts: dict[str, str], host: RuntimeHost, evidence: Path) -> None:
        self.facts = facts
        self.host = host
        self.evidence = evidence
        self.home = Path.home()
        self.lh_home = self.home / ".longhouse"
        self.bin = self.home / ".local/bin"
        self.releases = self.home / ".local/share/longhouse/releases"
        self.env = {
            **os.environ,
            "PATH": f"{self.bin}:{os.environ['PATH']}",
            "LONGHOUSE_TELEMETRY": "0",
            "LONGHOUSE_SKIP_UPDATE_NOTIFIER": "1",
            "LONGHOUSE_ORIGIN_KIND": "test_or_canary",
            "LONGHOUSE_LAUNCH_ACTOR": "automation",
            "LONGHOUSE_LAUNCH_SURFACE": "test",
        }
        self.env.pop("LONGHOUSE_HOME", None)

    def facade(
        self,
        *args: str,
        extra_env: dict[str, str] | None = None,
        check: bool = True,
        timeout: float = 120,
    ):
        return run(
            [str(self.bin / "longhouse"), *args],
            env={**self.env, **(extra_env or {})},
            check=check,
            timeout=timeout,
        )

    def engine(self, *args: str, check: bool = True):
        return run(
            [str(self.bin / "longhouse-engine"), *args],
            env=self.env,
            check=check,
            timeout=60,
        )

    def installed_version(self) -> str:
        identity = json.loads(self.facade("build-identity", "--json").stdout)
        engine, facade = identity["engine"]["version"], identity["facade"]["version"]
        if engine != facade:
            raise Failed(f"installed pair is split: engine {engine}, facade {facade}")
        return engine

    def update_status(self) -> dict[str, Any]:
        done = self.engine("update", "status", "--json", check=False)
        try:
            return json.loads(done.stdout) or {}
        except ValueError:
            return {}

    def agent_logs(self) -> str:
        directory = self.lh_home / "agent/logs"
        if not directory.exists():
            return ""
        # engine.log.<date> only: engine.stdout.log is launchd's capture and would interleave out of order.
        return "\n".join(p.read_text(errors="replace") for p in sorted(directory.glob("engine.log*")) if p.is_file())

    def supervisor(self) -> dict[str, Any]:
        if self.facts["supervisor"] == "systemd":
            shown = run(
                [
                    "systemctl",
                    "--user",
                    "show",
                    UNIT,
                    "-p",
                    "MainPID,NRestarts,ActiveState,SubState",
                ],
                check=False,
            ).stdout
            props = dict(line.split("=", 1) for line in shown.splitlines() if "=" in line)
            return {
                "manager": "systemd --user",
                "active": props.get("ActiveState") == "active",
                "pid": int(props.get("MainPID") or 0),
                "restarts": int(props.get("NRestarts") or 0),
                "state": f"{props.get('ActiveState')}/{props.get('SubState')}",
            }
        printed = run(["launchctl", "print", f"gui/{os.getuid()}/{LABEL}"], check=False).stdout
        pid = re.search(r"^\s*pid = (\d+)", printed, re.M)
        runs = re.search(r"^\s*runs = (\d+)", printed, re.M)
        state = re.search(r"^\s*state = (\w+)", printed, re.M)
        return {
            "manager": "launchd",
            "active": bool(pid) and (state is None or state[1] == "running"),
            "pid": int(pid[1]) if pid else 0,
            "restarts": max(int(runs[1]) - 1, 0) if runs else 0,
            "state": state[1] if state else "unknown",
        }

    def running_binary(self, pid: int) -> str:
        if not pid:
            return ""
        if self.facts["supervisor"] == "systemd":
            try:
                return os.path.realpath(f"/proc/{pid}/exe")
            except OSError:
                return ""
        listing = run(["lsof", "-p", str(pid), "-a", "-d", "txt", "-Fn"], check=False).stdout
        paths = [line[1:] for line in listing.splitlines() if line.startswith("n") and "longhouse-engine" in line]
        return os.path.realpath(paths[0]) if paths else ""

    def kickstart(self) -> None:
        if self.facts["supervisor"] == "systemd":
            run(["systemctl", "--user", "restart", UNIT])
        else:
            run(["launchctl", "kickstart", "-k", f"gui/{os.getuid()}/{LABEL}"])

    def stop_service(self) -> None:
        if self.facts["supervisor"] == "systemd":
            run(["systemctl", "--user", "disable", "--now", UNIT], check=False)
        else:
            run(["launchctl", "bootout", f"gui/{os.getuid()}/{LABEL}"], check=False)


def github_api_allowance() -> tuple[int, float] | None:
    """This runner's unauthenticated GitHub API allowance: (requests left, epoch seconds it resets), or None."""
    request = urllib.request.Request(RATE_LIMIT_URL, headers={"Accept": "application/vnd.github+json"})
    try:
        with urllib.request.urlopen(request, timeout=10) as response:  # noqa: S310
            core = json.load(response)["resources"]["core"]
        return int(core["remaining"]), float(core["reset"])
    except (OSError, ValueError, KeyError, TypeError):
        return None


def wait_for_api_allowance(
    *,
    follow_channel: bool,
    evidence: dict[str, Any],
    allowance=github_api_allowance,
    sleep=time.sleep,
    now=time.time,
) -> None:
    """Start the engine only when it can make the API request that finds the target.

    A pinned target needs no API request, so only --follow-channel waits. An exhausted allowance is a fact about the
    runner's address, not about the release: wait for its reset when that is near, otherwise fail and say so.
    """
    if not follow_channel:
        return
    seen = allowance()
    evidence["github_api_allowance_before"] = None if seen is None else {"remaining": seen[0], "reset": seen[1]}
    if seen is None or seen[0] >= API_ALLOWANCE_NEEDED:
        return
    remaining, reset = seen
    wait = max(0.0, reset - now()) + 5
    if wait > API_ALLOWANCE_MAX_WAIT:
        raise Failed(
            f"this runner's address has {remaining} unauthenticated GitHub API requests left until "
            f"{time.strftime('%H:%M:%S', time.gmtime(reset))} UTC, and the engine needs one to find the candidate; "
            "this is the runner, not the release: rerun the job"
        )
    log(f"this runner's address has {remaining} GitHub API requests left; waiting {wait:.0f} s for the reset")
    sleep(wait)
    seen = allowance()
    evidence["github_api_allowance_after_wait"] = None if seen is None else {"remaining": seen[0], "reset": seen[1]}


def refuse_unless_disposable() -> None:
    if os.environ.get("GITHUB_ACTIONS") != "true" or os.environ.get("RUNNER_ENVIRONMENT") != "github-hosted":
        raise SystemExit("machine_upgrade_test.py replaces the user's service and binaries; it runs only on a GitHub-hosted runner")


def _check_prerelease_channel_support(
    *,
    follow_channel: bool,
    to_is_prerelease: bool,
    from_tag: str,
    from_version: str,
    to_tag: str,
    status: dict[str, Any],
) -> None:
    if (
        follow_channel
        and to_is_prerelease
        and status.get("checked_at")
        and status.get("update_channel") is None
        and status.get("latest_version") == from_version
    ):
        raise Failed(
            f'{from_tag} predates channel: "candidate" support, so --follow-channel cannot resolve '
            f"prerelease {to_tag} (update status checked at {status.get('checked_at')} reported "
            f"latest_version={from_version} with update_channel=None); re-run without --follow-channel "
            "or from a newer baseline"
        )


def run_test(args: argparse.Namespace, evidence: dict[str, Any]) -> None:
    facts = platform_facts()
    evidence.update(platform=facts["platform"], target=facts["target"])
    to_tag = "v" + args.to_tag.lstrip("v")
    to_version = to_tag.lstrip("v")
    from_tag = resolve_from_tag(to_tag, args.from_tag)
    from_version = from_tag.lstrip("v")
    if version_key(from_tag) >= version_key(to_tag):
        raise Failed(f"{from_tag} is not older than {to_tag}")
    evidence.update(from_tag=from_tag, to_tag=to_tag, followed_channel=bool(args.follow_channel))
    release = gh_json(
        "release",
        "view",
        to_tag,
        "-R",
        REPO,
        "--json",
        "tagName,isPrerelease,isDraft,targetCommitish",
    )
    if release["isDraft"]:
        raise Failed(f"{to_tag} is a draft")
    evidence["to_is_prerelease"] = bool(release["isPrerelease"])
    prior = gh_json("release", "view", from_tag, "-R", REPO, "--json", "isPrerelease,isDraft")
    if prior["isPrerelease"] or prior["isDraft"]:
        raise Failed(f"{from_tag} is not a stable release")
    manifest = published_checksums(to_tag)

    evidence_dir = Path(args.evidence_dir)
    host = RuntimeHost(evidence_dir)
    machine = Machine(facts, host, evidence_dir)
    try:
        log(f"starting the published Runtime Host from {to_tag}")
        host.start(to_tag)

        (machine.home / ".claude/projects").mkdir(parents=True, exist_ok=True)
        log(f"installing {from_tag} with scripts/install.sh")
        # Use the previous release's installer, which knows its asset layout.
        previous_sha = gh_json("api", f"repos/{REPO}/commits/{from_tag}")["sha"]
        installer = evidence_dir / "previous-install.sh"
        run(
            [
                "curl",
                "-fsSL",
                "--retry",
                "3",
                f"https://raw.githubusercontent.com/{REPO}/{previous_sha}/scripts/install.sh",
                "-o",
                str(installer),
            ]
        )
        install = run(
            ["bash", str(installer)],
            env={
                **machine.env,
                "LONGHOUSE_INSTALL_VERSION": from_tag,
                # The installer defaults to everything; this fixture ships nothing old.
                "LONGHOUSE_IMPORT_SCOPE": "now",
                "LONGHOUSE_MACOS_APP_INSTALL_DIR": str(machine.home / "Applications"),
            },
            timeout=600,
        )
        (evidence_dir / "install.log").write_text(install.stdout + install.stderr)
        before = machine.installed_version()
        if before != from_version:
            raise Failed(f"after installing {from_tag} the machine reports {before}")
        if (machine.releases / to_version).exists():
            raise Failed(f"release directory for {to_version} existed before the update")
        evidence["version_before"] = before

        # The update is the daemon's own first tick, so the control file must exist before the service starts.
        control = {
            "policy": "apply",
            "channel": "candidate",
            "actor": "machine-upgrade-test",
            "reason": f"upgrade test {from_tag} -> {to_tag}",
        }
        if not args.follow_channel:
            control["pin_version"] = to_version
        (machine.lh_home / "agent").mkdir(parents=True, exist_ok=True)
        (machine.lh_home / "agent/update-control.json").write_text(json.dumps(control, indent=2))

        wait_for_api_allowance(follow_channel=bool(args.follow_channel), evidence=evidence)
        log("enrolling the machine and starting the service")
        machine.facade("auth", "--url", host.url, extra_env={"LONGHOUSE_DEVICE_TOKEN": host.token})
        machine.facade("machine", "scope", "--since", "now")
        repair = machine.facade("machine", "repair", "--repair-service", check=False, timeout=300)
        (evidence_dir / "repair.log").write_text(repair.stdout + repair.stderr)
        verdict = re.findall(r"\(([a-z_]+)\)\s*$", repair.stdout, re.M)
        evidence["repair_verdict"] = verdict[0] if verdict else None
        if repair.returncode != 0 or (verdict and (verdict[0] == "failed" or verdict[0].startswith("rejected_"))):
            raise Failed(f"service repair did not start the service: {repair.stdout[-1500:]}")
        service_path = (
            machine.home / "Library/LaunchAgents/com.longhouse.shipper.plist"
            if facts["platform"] == "macos"
            else machine.home / ".config/systemd/user/longhouse-shipper.service"
        )
        if not service_path.exists():
            raise Failed(f"no service definition at {service_path}")
        evidence["service_definition"] = str(service_path)
        if facts["platform"] == "macos":
            printed = run(["launchctl", "print", f"gui/{os.getuid()}/{LABEL}"], check=False)
            (evidence_dir / "launchctl-before.txt").write_text(printed.stdout + printed.stderr)
            log("launchctl print before the update:\n" + printed.stdout[:3000] + printed.stderr[:500])

        log(f"waiting for the daemon to update itself to {to_version}")
        deadline = time.monotonic() + UPDATE_DEADLINE
        status: dict[str, Any] = {}
        while time.monotonic() < deadline:
            status = machine.update_status()
            logs = machine.agent_logs()
            sup = machine.supervisor()
            # The status file is not the evidence: after the restart the new daemon has not always rewritten it yet.
            # The binaries on disk, the supervisor's state and the log are.
            if (
                machine.installed_version() == to_version
                and sup["active"]
                and sup["restarts"] >= 1
                and EXITED_FOR_UPDATE in logs
                and logs.count("Daemon ready") >= 2
            ):
                break
            _check_prerelease_channel_support(
                follow_channel=bool(args.follow_channel),
                to_is_prerelease=bool(release["isPrerelease"]),
                from_tag=from_tag,
                from_version=from_version,
                to_tag=to_tag,
                status=status,
            )
            if status.get("restart_required") and status.get("apply_blocked_reason") == "supervisor_would_not_restart":
                # The engine swapped the binaries but, by its own safety rule, did not exit: it does not trust the
                # installed service definition to bring it back. Without the fallback that is the failure.
                if not args.manual_restart_fallback:
                    raise Failed(
                        "the engine staged the update but would not restart under its supervisor "
                        f"({status.get('apply_blocked_reason')}); the installed {from_tag} cannot self-update here"
                    )
                log(f"{from_tag} will not restart itself under {facts['supervisor']}; kickstarting the service (fallback)")
                evidence["restart_mode"] = "kickstart_fallback"
                machine.kickstart()
                fallback_started = time.monotonic()
                while time.monotonic() - fallback_started < 120:
                    sup = machine.supervisor()
                    if (
                        sup["active"]
                        and machine.installed_version() == to_version
                        and machine.running_binary(sup["pid"]) == os.path.realpath(machine.releases / to_version / "longhouse-engine")
                        and sup["restarts"] >= 1
                    ):
                        break
                    time.sleep(3)
                break
            time.sleep(5)
        else:
            rate_limited = "rate limit" in str(status.get("last_error") or "")
            raise Failed(
                f"the machine did not come back on {to_version} within {UPDATE_DEADLINE:.0f} s"
                + ("; GitHub refused the engine's release lookup for this runner's address (rate limit)" if rate_limited else "")
                + f"; status {json.dumps(status)[:800]}"
            )
        evidence["update_status_after_restart"] = {
            k: status.get(k)
            for k in (
                "installed_version",
                "latest_version",
                "update_channel",
                "pinned_version",
                "restart_required",
                "staged_version",
                "last_error",
                "last_apply_error",
                "apply_blocked_reason",
                "channel",
            )
        }
        if status.get("last_apply_error") or status.get("last_error"):
            raise Failed(f"update status carries an error: {status.get('last_apply_error') or status.get('last_error')}")
        if status.get("latest_version") != to_version:
            raise Failed(f"the engine resolved {status.get('latest_version')} as its target, not {to_version}")

        after = machine.installed_version()
        if after != to_version:
            raise Failed(f"installed pair reports {after}, not {to_version}")
        evidence["version_after"] = after
        if str(machine.engine("--version").stdout).find(to_version) < 0:
            raise Failed("longhouse-engine --version does not name the target")

        sup = machine.supervisor()
        binary = machine.running_binary(sup["pid"])
        expected_binary = os.path.realpath(machine.releases / to_version / "longhouse-engine")
        evidence["supervisor"] = {
            **sup,
            "running_binary": binary,
            "expected_binary": expected_binary,
        }
        if not sup["active"]:
            raise Failed(f"{sup['manager']} does not show the service running: {sup}")
        if sup["restarts"] < 1:
            raise Failed(f"{sup['manager']} recorded no restart of the service: {sup}")
        if binary != expected_binary:
            raise Failed(f"the supervised process runs {binary or 'an unknown binary'}, not {expected_binary}")
        ready_deadline = time.monotonic() + 90
        while machine.agent_logs().count("Daemon ready") < 2 and time.monotonic() < ready_deadline:
            time.sleep(3)
        logs = machine.agent_logs()
        if logs.count("Daemon ready") < 2:
            raise Failed("the engine log shows fewer than two daemon starts")
        if evidence.get("restart_mode") != "kickstart_fallback":
            evidence["restart_mode"] = "automatic"
            exit_at = logs.find(EXITED_FOR_UPDATE)
            if exit_at < 0 or logs.rfind("Daemon ready") < exit_at:
                raise Failed("the engine log shows no daemon start after the update exit")
            if sup["restarts"] != 1:
                raise Failed(f"the service restarted {sup['restarts']} times for one update (a restart loop?): {sup}")

        # Checksum verification: the stager refuses an asset whose digest differs from the published manifest, so
        # the bytes it left on disk must equal the manifest. Compare them independently here.
        target = facts["target"]
        tested = {}
        for name, asset in (
            ("longhouse", f"longhouse-{target}"),
            ("longhouse-engine", f"longhouse-engine-{target}"),
        ):
            actual = sha256_file(machine.releases / to_version / name)
            if manifest.get(asset) != actual:
                raise Failed(f"{name} on disk is {actual}, the published manifest says {manifest.get(asset)}")
            tested[name] = actual
        evidence["checksums_match_manifest"] = tested
        evidence["releases_on_disk"] = sorted(p.name for p in machine.releases.iterdir()) if machine.releases.exists() else []

        log("shipping a fixture session through the updated agent")
        session_id = str(uuid4())
        now = time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())
        text = FIXTURE.read_text().replace(FIXTURE_ID, session_id)
        text = re.sub(r'"timestamp":"[^"]+"', f'"timestamp":"{now}"', text)
        transcript = machine.home / ".claude/projects/upgrade-test" / f"{session_id}.jsonl"
        transcript.parent.mkdir(parents=True, exist_ok=True)
        transcript.write_text(text)
        deadline = time.monotonic() + 120
        events: list[Any] = []
        while time.monotonic() < deadline:
            code, payload = host.get(f"/api/agents/storage/v2/sessions/{session_id}/events")
            if code == 404:
                code, payload = host.get(f"/api/agents/sessions/{session_id}/events")
            if code == 200 and payload is not None:
                events = payload.get("events", payload) if isinstance(payload, dict) else payload
                if len(events) >= 2:
                    break
            time.sleep(2)
        if len(events) < 2:
            raise Failed(f"the updated agent did not ship the fixture session {session_id}\n" + host.output_tail()[-1500:])
        evidence["shipped_session"] = {"session_id": session_id, "events": len(events)}

        evidence["engine"] = {
            "asset": f"longhouse-engine-{target}",
            "engine_sha256": tested["longhouse-engine"],
        }
        evidence["facade_sha256"] = tested["longhouse"]
    finally:
        machine.stop_service()
        host.stop()
        logs_dir = machine.lh_home / "agent/logs"
        if logs_dir.exists():
            shutil.copytree(logs_dir, evidence_dir / "agent-logs", dirs_exist_ok=True)
        if machine.facts["supervisor"] == "systemd":
            (evidence_dir / "journal.txt").write_text(
                run(
                    ["journalctl", "--user", "-u", UNIT, "--no-pager", "-n", "300"],
                    check=False,
                ).stdout
            )
        else:
            (evidence_dir / "launchctl.txt").write_text(run(["launchctl", "print", f"gui/{os.getuid()}/{LABEL}"], check=False).stdout)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__.splitlines()[0])
    parser.add_argument("--to-tag", required=True)
    parser.add_argument("--from-tag", default="auto")
    parser.add_argument("--follow-channel", action="store_true")
    parser.add_argument(
        "--manual-restart-fallback",
        action="store_true",
        help="restart the service by hand when the installed release will not restart itself; the receipt says so and the promotion refuses it",
    )
    parser.add_argument("--receipt", required=True)
    parser.add_argument("--evidence-dir", required=True)
    parser.add_argument("--to-sha", default="")
    args = parser.parse_args(argv)
    refuse_unless_disposable()
    Path(args.evidence_dir).mkdir(parents=True, exist_ok=True)
    evidence: dict[str, Any] = {
        "schema_version": 1,
        "kind": "machine-upgrade",
        "source_sha": args.to_sha,
    }
    try:
        run_test(args, evidence)
        evidence["result"] = "passed"
        code = 0
    except (Failed, subprocess.TimeoutExpired) as failure:
        evidence["result"] = "failed"
        evidence["reason"] = str(failure)[:2000]
        print(f"[upgrade-test] FAILED: {failure}", file=sys.stderr)
        code = 1
    Path(args.receipt).write_text(json.dumps(evidence, indent=2, sort_keys=True) + "\n")
    log(f"{evidence['result']}: {json.dumps({k: evidence.get(k) for k in ('platform', 'from_tag', 'to_tag', 'version_after')})}")
    return code


if __name__ == "__main__":
    sys.exit(main())
