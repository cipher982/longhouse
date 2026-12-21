#!/usr/bin/env python3
"""remote.sh refuses bad settings before it touches the guest.

The script is copied into a temp checkout with its output root pointed there (it
otherwise writes the shared /tmp/agents/remote ssh config), and `ssh`/`rsync` on PATH
are stubs that record a call and fail. A refusal is therefore exit != 0 with the
reason on stderr and no call recorded.
"""

from __future__ import annotations

import fcntl
import os
import shutil
import subprocess
import tempfile
import threading
import unittest
from pathlib import Path

SCRIPT = Path(__file__).resolve().parents[1] / "ops" / "remote.sh"


class RemoteSettingsTests(unittest.TestCase):
    def run_remote(
        self, *args: str, env: dict | None = None, guest_ok: bool = False
    ) -> tuple[subprocess.CompletedProcess, list[str]]:
        """With guest_ok the stubs succeed, and the ssh stub saves what it is fed on stdin to write program.sh."""
        with tempfile.TemporaryDirectory(prefix="longhouse-remote-test-") as directory:
            root = Path(directory)
            subprocess.run(["git", "init", "-q", str(root)], check=True)
            (root / "scripts" / "ops").mkdir(parents=True)
            source = SCRIPT.read_text().replace("OUT_ROOT=/tmp/agents/remote", f"OUT_ROOT={root / 'out'}", 1)
            self.assertIn(str(root / "out"), source)
            script = root / "scripts" / "ops" / "remote.sh"
            script.write_text(source)
            script.chmod(0o755)
            key = root / "key"
            key.write_text("not a key\n")
            bin_dir = root / "bin"
            bin_dir.mkdir()
            calls = root / "calls"
            for name in ("ssh", "rsync"):
                stub = bin_dir / name
                save = f'case "$*" in *program.sh*"&&"*) cat > "{root / "program"}";; esac\n' if name == "ssh" else ""
                if name == "ssh":
                    save += 'case "$*" in *"exec bash /work/agents/"*) [ "$INTERRUPT" = 1 ] && kill -TERM "$PPID"; exit "${RUN_CODE:-0}";; esac\n'
                else:
                    save += 'if [ -n "$SYNC_CODE" ]; then exit "$SYNC_CODE"; fi\n'
                stub.write_text(f'#!/bin/sh\necho "{name} $*" >> "{calls}"\n{save}exit {0 if guest_ok else 255}\n')
                stub.chmod(0o755)
            environment = {
                "PATH": f"{bin_dir}:{os.environ['PATH']}",
                "HOME": str(root),
                "REMOTE_KEY": str(key),
            }
            environment.update(env or {})
            result = subprocess.run(
                ["bash", str(script), *args], env=environment, capture_output=True, text=True, timeout=60, cwd=root
            )
            for prefix in ("stdin-", "excludes-"):
                self.assertFalse(list((root / "out").glob(f"{prefix}*")), result.stderr)
            recorded = calls.read_text().splitlines() if calls.exists() else []
            self.program = (root / "program").read_text() if (root / "program").exists() else ""
            return result, recorded

    def assert_refused(self, result: subprocess.CompletedProcess, calls: list[str], needle: str) -> None:
        self.assertNotEqual(result.returncode, 0, result.stderr)
        self.assertIn(needle, result.stderr)
        self.assertEqual(calls, [], "the guest must not be contacted")

    def test_a_malformed_slot_count_is_refused_not_spun_on(self) -> None:
        for value in ("abc", "0", "2;id", "-1"):
            with self.subTest(value=value):
                result, calls = self.run_remote("run", "true", env={"REMOTE_SLOTS": value})
                self.assert_refused(result, calls, "REMOTE_SLOTS")

    def test_no_wait_defers_an_offline_guest_without_syncing_or_retrying(self) -> None:
        result, calls = self.run_remote("run", "--no-wait", "true")
        self.assertEqual(result.returncode, 75)
        self.assertEqual(len(calls), 1)
        self.assertIn("ConnectTimeout=5", calls[0])

    def test_no_wait_defers_transport_failures_but_preserves_a_failed_test(self) -> None:
        missing, calls = self.run_remote("run", "--no-wait", "true", env={"REMOTE_KEY": "/no/such/key"})
        self.assertEqual((missing.returncode, calls), (75, []))
        for env, expected in [({"SYNC_CODE": "12"}, 75), ({"RUN_CODE": "255"}, 75), ({"RUN_CODE": "1"}, 1)]:
            with self.subTest(env=env):
                result, calls = self.run_remote("run", "--no-wait", "true", guest_ok=True, env=env)
                self.assertEqual(result.returncode, expected, result.stderr)
                self.assertIn("rm -rf -- /work/agents/", calls[-1])
                if "SYNC_CODE" in env:
                    self.assertFalse(any("exec bash /work/agents/" in call for call in calls))

    def test_interrupted_client_removes_fifo_and_its_guest_directory(self) -> None:
        result, calls = self.run_remote("run", "--no-wait", "true", guest_ok=True, env={"INTERRUPT": "1"})
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rm -rf -- /work/agents/", calls[-1])

    def test_a_malformed_timeout_is_refused(self) -> None:
        for value in ("abc", "10s", "5;id"):
            with self.subTest(value=value):
                result, calls = self.run_remote("run", "true", env={"REMOTE_TIMEOUT": value})
                self.assert_refused(result, calls, "REMOTE_TIMEOUT")

    def test_out_paths_must_stay_inside_the_checkout(self) -> None:
        for value in ("", "/etc/passwd", "..", "../x", "a/../b", "a/.."):
            with self.subTest(value=value):
                result, calls = self.run_remote("run", "--out", value, "true")
                self.assert_refused(result, calls, "--out")

    def test_a_dotted_name_is_not_a_traversal(self) -> None:
        # Reaches the guest probe (the stub ssh fails it): the flag itself was accepted.
        result, calls = self.run_remote("run", "--out", "docs/v1..2/file.json", "true")
        self.assertNotIn("--out needs", result.stderr)
        self.assertTrue(calls, "an ordinary --out path should get as far as the guest")

    def test_the_guest_program_goes_on_stdin_and_every_ssh_command_line_stays_short(self) -> None:
        # Tailscale SSH on `ci` journals each command line; the program sent inline was 35% of its journal lines.
        result, calls = self.run_remote("run", "--env", "A=1", "echo hello; exit 3", guest_ok=True)
        self.assertEqual(result.returncode, 0, result.stderr)  # the stub guest "ran" it and exited 0
        ssh_lines = [line for line in calls if line.startswith("ssh ")]
        self.assertTrue(any(line.endswith(".sh") and "exec bash /work/agents/" in line for line in ssh_lines), ssh_lines)
        for line in ssh_lines:
            command = line.partition(" remote-build ")[2]
            self.assertLess(len(command), 600, command)  # the run directory's paths, nothing per command
            self.assertNotIn("watchdog", line)
            self.assertNotIn("echo hello", line)
        self.assertIn("watchdog", self.program)
        self.assertIn("cmd=echo\\ hello\\;\\ exit\\ 3", self.program.splitlines()[0])
        self.assertIn("export\\ A=1", self.program.splitlines()[0])


def guest_program(run: str, cmd: str, extra_env: str = "", no_wait: bool = False) -> str:
    """The program remote.sh writes to /work/agents/<run>/program.sh, from its own functions."""
    functions = f'source <(sed -n "/^guest_program()/,/^}}/p; /^remote_program()/,/^}}/p" {SCRIPT})'
    return subprocess.run(
        ["bash", "-c", f'{functions}; SLOTS=1 TIMEOUT=30; guest_program "$@"', "_", run, cmd, extra_env, str(int(no_wait))],
        capture_output=True,
        text=True,
        check=True,
    ).stdout


@unittest.skipUnless(shutil.which("setsid") and shutil.which("flock"), "the guest program needs util-linux")
class RemoteGuestProgramTests(unittest.TestCase):
    def test_output_closes_when_the_command_exits(self) -> None:
        """The client hung for an hour after a finished run: the stdin watchdog's
        `cat` outlived the trap that killed only its parent shell, held the ssh
        channel's stdout open, and ssh waited for EOF that never came."""
        self.check_guest(busy=False)

    def test_no_wait_defers_a_busy_slot_and_closes_the_channel(self) -> None:
        self.check_guest(busy=True)

    def test_a_run_that_exits_before_the_watchdog_has_its_own_session_closes_the_channel(self) -> None:
        """A busy --no-wait run can finish before setsid(2) has created the group
        the exit trap signals; the watchdog then survived and held the channel open."""
        self.check_guest(busy=True, setsid_delay=1)

    def check_guest(self, busy: bool, setsid_delay: int = 0) -> None:
        run = "guest-test"
        program = guest_program(run, "true", no_wait=busy)
        self.assertIn("watchdog", program)
        with tempfile.TemporaryDirectory(prefix="longhouse-remote-guest-") as directory:
            work = Path(directory) / "work"
            (work / "agents" / run / "src").mkdir(parents=True)
            if busy:
                slots = work / "agents" / "slots"
                slots.mkdir()
                lock = (slots / "1.lock").open("w")
                self.addCleanup(lock.close)
                fcntl.flock(lock, fcntl.LOCK_EX)
            script = work / "agents" / run / "program.sh"
            script.write_text(program.replace("/work/", f"{work}/"))
            environment = dict(os.environ)
            if setsid_delay:
                stub = Path(directory) / "bin" / "setsid"
                stub.parent.mkdir()
                stub.write_text(f'#!/bin/sh\nsleep {setsid_delay}\nexec {shutil.which("setsid")} "$@"\n')
                stub.chmod(0o755)
                environment["PATH"] = f"{stub.parent}:{environment['PATH']}"
            # stdin stays open the way an ssh channel does while the client waits.
            process = subprocess.Popen(
                ["bash", str(script)],
                stdin=subprocess.PIPE,
                stdout=subprocess.PIPE,
                stderr=subprocess.PIPE,
                env=environment,
                start_new_session=True,
            )
            # Drain both pipes to EOF, which is what ssh waits for before the
            # client can exit. stdin is deliberately left open throughout.
            output: dict[str, bytes] = {}
            readers = [
                threading.Thread(target=lambda name=name, pipe=pipe: output.__setitem__(name, pipe.read()))
                for name, pipe in (("stdout", process.stdout), ("stderr", process.stderr))
            ]
            for reader in readers:
                reader.start()
            for reader in readers:
                reader.join(timeout=20)
            hung = any(reader.is_alive() for reader in readers)
            if hung:
                os.killpg(process.pid, 9)
            process.stdin.close()
            process.wait(timeout=10)
            for reader in readers:
                reader.join(timeout=10)
            process.stdout.close()
            process.stderr.close()
            self.assertFalse(hung, "the guest program's output stayed open after its command exited")
            stderr = output.get("stderr", b"")
            expected = 75 if busy else 0
            self.assertEqual(process.returncode, expected, stderr.decode())
            self.assertEqual((work / "agents" / run / "exit").read_text().strip(), str(expected))


if __name__ == "__main__":
    unittest.main(verbosity=1)
