"""Boundaries of the native dispatch preflight and the checkout it depends on."""

from __future__ import annotations

import importlib.util
import json
import os
import re
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location(
    "native_test_isolation", ROOT / "scripts/qa/native-test-isolation.py"
)
native = importlib.util.module_from_spec(spec)
sys.modules[spec.name] = native
spec.loader.exec_module(native)


class AuthenticatedGhBoundaryTests(unittest.TestCase):
    def test_missing_gh_names_the_credential_not_the_command(self):
        with mock.patch.object(
            native.subprocess, "run", side_effect=FileNotFoundError("gh")
        ):
            with self.assertRaises(ValueError) as context:
                native.require_authenticated_gh()
        self.assertIn("gh auth login", str(context.exception))
        self.assertIn("GitHub CLI", str(context.exception))

    def test_unauthenticated_gh_is_reported_as_such(self):
        failure = subprocess.CalledProcessError(1, ["gh", "auth", "status"])
        with mock.patch.object(native.subprocess, "run", side_effect=failure):
            with self.assertRaises(ValueError) as context:
                native.require_authenticated_gh()
        self.assertIn("gh auth login", str(context.exception))

    def test_authenticated_gh_passes_through(self):
        with mock.patch.object(native.subprocess, "run", return_value=None):
            native.require_authenticated_gh()


boundary_spec = importlib.util.spec_from_file_location(
    "test_boundary", ROOT / "scripts/qa/test_boundary.py"
)
boundary = importlib.util.module_from_spec(boundary_spec)
boundary_spec.loader.exec_module(boundary)


sys.modules["test_boundary"] = boundary
bootstrap_spec = importlib.util.spec_from_file_location("native_test_bootstrap", ROOT / "scripts/qa/native-test-bootstrap.py")
bootstrap = importlib.util.module_from_spec(bootstrap_spec)
bootstrap_spec.loader.exec_module(bootstrap)


class WarmSimulatorTests(unittest.TestCase):
    """A run may start on the last run's booted simulator only when that run passed, and only wiped."""

    def pick(self, name: str, state: str = "Booted", age: float = 60, wipe: Exception | None = None):
        with tempfile.TemporaryDirectory() as directory:
            plist = Path(directory) / "disabled.plist"
            plist.touch()
            os.utime(plist, (0, bootstrap.time.time() - age))
            with (
                mock.patch.object(bootstrap, "_launchd_state_dir", return_value=Path(directory)),
                mock.patch.object(bootstrap, "_wiped", side_effect=wipe) as wiped,
                mock.patch.object(bootstrap, "_simctl") as simctl,
                mock.patch("builtins.print"),
            ):
                found = bootstrap.warm_simulator({"ios": [{"name": name, "state": state, "udid": "U"}]}, "ios")
            return found, wiped.called, simctl.call_args

    def test_a_warm_simulator_is_claimed_and_wiped(self):
        found, wiped, renamed = self.pick(bootstrap.WARM_SIMULATOR)
        self.assertEqual((found, wiped), ("U", True))
        self.assertEqual(renamed.args, ("rename", "U", bootstrap.RUNNING_SIMULATOR))

    def test_any_other_simulator_is_refused(self):
        self.assertIsNone(self.pick(bootstrap.RUNNING_SIMULATOR)[0], "a failed or killed run left it")
        self.assertIsNone(self.pick(bootstrap.WARM_SIMULATOR, state="Shutdown")[0])
        self.assertIsNone(self.pick(bootstrap.WARM_SIMULATOR, age=bootstrap.WARM_SECONDS + 60)[0])
        self.assertIsNone(self.pick(bootstrap.WARM_SIMULATOR, wipe=subprocess.CalledProcessError(1, "simctl"))[0])

    def test_only_a_run_that_passed_keeps_its_simulator(self):
        devices = {"devices": {"ios": [{"name": name, "udid": name} for name in
                   (bootstrap.TEMPLATE_SIMULATOR, bootstrap.WARM_SIMULATOR, bootstrap.RUNNING_SIMULATOR)]}}
        for keep_warm, deleted in ((True, {bootstrap.RUNNING_SIMULATOR}), (False, {bootstrap.RUNNING_SIMULATOR, bootstrap.WARM_SIMULATOR})):
            with (
                mock.patch.object(bootstrap, "_simctl", return_value=json.dumps(devices)),
                mock.patch.object(bootstrap.subprocess, "run") as run,
                mock.patch.object(bootstrap.shutil, "rmtree"),
            ):
                bootstrap.remove_simulators({}, keep_warm=keep_warm)
            self.assertEqual({call.args[0][3] for call in run.call_args_list if call.args[0][2] == "delete"}, deleted)


class NativeRunnerBoundaryTests(unittest.TestCase):
    def runner(self, **environment: str) -> bool:
        with mock.patch.dict(os.environ, environment, clear=True):
            with mock.patch.object(boundary.sys, "platform", "darwin"):
                return boundary.native_runner()

    def test_a_github_hosted_vm_and_the_wisp_runner_are_native_runners(self):
        self.assertTrue(
            self.runner(GITHUB_ACTIONS="true", RUNNER_ENVIRONMENT="github-hosted")
        )
        self.assertTrue(
            self.runner(
                GITHUB_ACTIONS="true", RUNNER_ENVIRONMENT="self-hosted", RUNNER_NAME="wisp"
            )
        )

    def test_any_other_self_hosted_runner_and_a_plain_login_are_not(self):
        self.assertFalse(
            self.runner(
                GITHUB_ACTIONS="true", RUNNER_ENVIRONMENT="self-hosted", RUNNER_NAME="cinder"
            )
        )
        self.assertFalse(self.runner(RUNNER_ENVIRONMENT="self-hosted", RUNNER_NAME="wisp"))
        self.assertFalse(self.runner())


    def test_direct_ssh_is_only_for_ios_on_wisp(self):
        with mock.patch.dict(os.environ, {"SSH_CONNECTION": "test"}, clear=True), \
             mock.patch.object(boundary.sys, "platform", "darwin"), \
             mock.patch.object(boundary.subprocess, "check_output", return_value="wisp") as host:
            self.assertTrue(boundary.native_runner("test-ios"))
            self.assertFalse(boundary.native_runner("test-install"))
            self.assertFalse(boundary.native_runner())
            host.return_value = "cinder"
            self.assertFalse(boundary.native_runner("test-ios"))


class DispatchRunsOnTheBenchTests(unittest.TestCase):
    def test_automatic_ios_checks_use_wisp(self):
        workflow = (ROOT / ".github/workflows/contract-first-ci.yml").read_text()
        job = workflow.split("\n  ios-tests:", 1)[1].split("\n  e2e-core:", 1)[0]
        self.assertIn("runs-on: wisp", job)
        self.assertIn("native-test-bootstrap.py --target test-ios", job)

    def test_dirty_ios_runs_without_gh_and_returns_failure_evidence(self):
        with tempfile.TemporaryDirectory() as scratch:
            options = Path(scratch) / "options.json"
            options.write_text('{"IOS_TEST_FILTER":"Example"}')
            out = Path(scratch) / "out"
            args = native.argparse.Namespace(target="test-ios", options_json=options, artifact_dir=out, timeout=60)
            commands = []

            def run(argv, **kwargs):
                commands.append(argv)
                if argv[0] == "rsync":
                    (out / "receipt.json").write_text('{"cleanup":true,"exit_code":7}')
                return subprocess.CompletedProcess(argv, 0)  # macOS PTY masks the failure

            with mock.patch.dict(os.environ, {}, clear=True), \
                 mock.patch.object(native, "RUNNER_HOST", "wisp"), \
                 mock.patch.object(native, "capture", side_effect=["wisp", " M ios/file.swift"]), \
                 mock.patch.object(native.subprocess, "check_output", return_value=b"archive") as archive, \
                 mock.patch.object(native.subprocess, "run", side_effect=run):
                self.assertEqual(native.run(args), 7)
            self.assertIn("scripts/ci/select_ios_simulator.py", archive.call_args.args[0])
            receipt = json.loads((out / "receipt.json").read_text())
            self.assertTrue(receipt["dirty"])
            self.assertEqual(receipt["transport"], "ssh")
            self.assertEqual([Path(cmd[0]).name for cmd in commands], ["bench.sh", "ssh", "ssh", "rsync"])
            self.assertEqual(commands[0][1], "sync")
            self.assertIn("IOS_TEST_FILTER", commands[2][-1])

    def test_dispatch_from_inside_the_bench_lock_is_refused_not_deadlocked(self):
        """bench.sh holds the lock the dispatched job waits for on the same Mac."""

        with tempfile.TemporaryDirectory() as scratch:
            options = Path(scratch) / "options.json"
            options.write_text("{}")
            args = native.argparse.Namespace(
                target="test-ios",
                options_json=options,
                artifact_dir=Path(scratch) / "out",
                timeout=1,
            )
            with mock.patch.dict(os.environ, {"BENCH_OUT": scratch}):
                with self.assertRaises(ValueError) as context:
                    native.run(args)
        self.assertIn("bench lock", str(context.exception))

    def test_the_workflow_runs_on_wisp_and_leaves_no_actions_artifact(self):
        workflow = (ROOT / ".github/workflows/native-test-isolation.yml").read_text()
        self.assertIn("runs-on: wisp", workflow)
        self.assertNotIn("upload-artifact", workflow)
        self.assertIn(native.EVIDENCE_DIR, workflow)

    def test_gh_run_watch_uses_rate_budget_interval(self):
        source = (ROOT / "scripts/qa/native-test-isolation.py").read_text()
        self.assertIn('"--interval"', source)
        self.assertIn('"45"', source)
        self.assertIn('"--compact"', source)


class DispatchTargetsTheCallerRevisionTests(unittest.TestCase):
    def test_workflow_checks_out_the_dispatched_source_sha(self):
        """The workflow definition comes from main; the tested revision does not.

        Reading a dispatched run's own head_sha as "what was tested" is the error
        this pins: the VM checks out inputs.source_sha.
        """

        workflow = (ROOT / ".github/workflows/native-test-isolation.yml").read_text()
        checkout = workflow.split("- uses: actions/checkout", 1)[1].split("- ", 1)[0]
        self.assertIn("ref: ${{ inputs.source_sha }}", checkout)


class NoHostedRunnerTests(unittest.TestCase):
    # Workflows (None: every job) or single jobs that must run on a GitHub-hosted runner:
    # verify-machine-upgrade needs fresh, never-used machines; pull requests from forks must
    # never reach a self-hosted runner; release signing runs in the release-signing
    # environment, the one place the signing key exists; and every macOS job a CLI release waits
    # on runs on a hosted Mac. TestFlight asks for a hosted Mac first and falls back to wisp.
    HOSTED_RUNNER_JOBS = {
        "verify-machine-upgrade.yml": None,
        "pull-request.yml": None,
        # A release is built, cut and signed only on hosted runners: the self-hosted lanes run third-party
        # packages, and neither a build cache nor a token that can push may sit beside them (2026-12-21).
        "local-runtime-release.yml": None,
        "cut-release.yml": None,
        "provider-nightly.yml": {"bump"},
        "launch-gate.yml": {
            "installer-smoke",
            "installer-public-canary",
            "runtime-packaging-macos",
        },
        "verify-release-install.yml": None,
        "ios-testflight.yml": None,
    }

    def test_no_workflow_asks_for_a_hosted_runner(self):
        """Linux jobs run on the self-hosted pools and bench-only macOS jobs on wisp. Hosted jobs are free on
        this public repository, but only a job listed above may ask for one."""

        offenders = []
        for workflow in sorted((ROOT / ".github/workflows").glob("*.yml")):
            allowed = self.HOSTED_RUNNER_JOBS.get(workflow.name, set())
            if allowed is None:
                continue
            job = None
            in_jobs = False
            for number, line in enumerate(workflow.read_text().splitlines(), 1):
                code = line.split("#", 1)[0]
                if re.match(r"^jobs:\s*$", code):
                    in_jobs = True
                    continue
                job_key = re.match(r"^  ([A-Za-z0-9_-]+):\s*$", code)
                if in_jobs and job_key:
                    job = job_key.group(1)
                if not ("runs-on" in code or "os:" in code):
                    continue
                if job in allowed:
                    continue
                if "macos-" in code or "ubuntu-" in code or "windows-" in code:
                    offenders.append(f"{workflow.name}:{number}: {line.strip()}")
        self.assertEqual(offenders, [])

    def test_a_release_never_touches_a_self_hosted_runner(self):
        for name in ("local-runtime-release.yml", "cut-release.yml"):
            workflow = (ROOT / ".github/workflows" / name).read_text()
            runners = re.findall(r"(?:runs-on|runner): *([\w.-]+)", workflow)
            self.assertTrue(runners, name)
            for runner in runners:
                self.assertRegex(runner, r"^(ubuntu|macos)-", name)
        self.assertIn("--deny-self-hosted-runners", (ROOT / ".github/workflows/local-runtime-release.yml").read_text())

    def test_the_bench_lock_wrapper_only_locks_on_wisp(self):
        wrapper = ROOT / "scripts/ci/with-bench-lock.sh"
        elsewhere = subprocess.run(
            [str(wrapper), "echo", "ran"],
            env={"PATH": os.environ["PATH"]},
            capture_output=True,
            text=True,
        )
        self.assertEqual((elsewhere.returncode, elsewhere.stdout.strip()), (0, "ran"))
        body = wrapper.read_text()
        self.assertIn("/tmp/longhouse-bench.lock", body)
        self.assertIn('RUNNER_NAME:-}" == "wisp"', body)



class SetupUvPinTests(unittest.TestCase):
    def test_every_setup_uv_step_names_one_uv_version(self):
        """Without `version`, setup-uv asks raw.githubusercontent.com for the latest uv first; a failed fetch failed
        the 2026-12-08 nightly and a Release archive job before any of their own work ran."""

        versions, unpinned = set(), []
        for path in sorted([*(ROOT / ".github/workflows").glob("*.yml"), *(ROOT / ".github/actions").glob("*/action.yml")]):
            lines = path.read_text().splitlines()
            for number, line in enumerate(lines):
                match = re.match(r"^(\s*)(- )?uses: astral-sh/setup-uv@", line)
                if not match:
                    continue
                indent = len(match.group(1)) + (2 if match.group(2) else 0)
                step = []
                for following in lines[number + 1 :]:
                    if following.strip() and len(following) - len(following.lstrip()) < indent:
                        break
                    if following.strip().startswith("- ") and len(following) - len(following.lstrip()) == indent - 2:
                        break
                    step.append(following)
                found = re.search(r'^\s*version:\s*"([^"]+)"', "\n".join(step), re.MULTILINE)
                if found:
                    versions.add(found.group(1))
                else:
                    unpinned.append(f"{path.relative_to(ROOT)}:{number + 1}")
        self.assertEqual(unpinned, [])
        self.assertEqual(len(versions), 1, versions)

if __name__ == "__main__":
    unittest.main()
