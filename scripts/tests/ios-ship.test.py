"""What `make ios-ship` may claim: a build being published is never reported as being on the phone."""

import importlib.util
import sys
import unittest
from pathlib import Path
from unittest import mock

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("ios_ship", ROOT / "scripts" / "ops" / "ios_ship.py")
ios_ship = importlib.util.module_from_spec(spec)
# dataclass looks its module up by name.
sys.modules["ios_ship"] = ios_ship
spec.loader.exec_module(ios_ship)

OLD, SHA, NEW = "a" * 40, "b" * 40, "c" * 40
ORDER = {OLD[:8]: 0, SHA[:8]: 1, NEW[:8]: 2}


def contains(newer: str, older: str) -> bool:
    return ORDER[newer[:8]] >= ORDER[older[:8]]


def run(run_id: int, sha: str, status: str = "completed", conclusion: str = "success") -> dict:
    return {"databaseId": run_id, "displayTitle": f"TestFlight {sha}", "status": status, "conclusion": conclusion, "url": f"run/{run_id}"}


def titled(title: str, row: dict) -> dict:
    return {**row, "displayTitle": row["displayTitle"].replace("TestFlight", title)}


def phone(build: str, delivery: str = "testflight") -> dict:
    return {"app_build_id": build, "delivery": delivery, "last_seen_at": "2026-12-25T19:00:00Z"}


@mock.patch.object(ios_ship, "contains", contains)
class IosShipTest(unittest.TestCase):
    def test_reads_the_commit_out_of_every_build_id_the_app_sends(self) -> None:
        self.assertEqual(ios_ship.build_commit("0.1.117 (9e4dd3fa)"), "9e4dd3fa")
        self.assertEqual(ios_ship.build_commit("0.1.117-dev+9e4dd3fa"), "9e4dd3fa")
        # Local edits are not the commit they started from.
        for build in ("0.1.117-dev+9e4dd3fa.dirty", "0.1.117", "", None):
            self.assertIsNone(ios_ship.build_commit(build))

    def test_a_published_build_is_not_on_the_phone_until_the_phone_says_so(self) -> None:
        installed, running, note, _ = ios_ship.phone_state([phone(f"1 ({OLD[:8]})")], SHA)
        self.assertEqual((installed, running), (None, False))
        self.assertIn("updates the app by itself", note)
        installed, running, _, _ = ios_ship.phone_state([phone(f"1 ({NEW[:8]})")], SHA)
        self.assertEqual((installed, running), (True, True))

    def test_a_phone_that_went_back_to_an_older_build_is_not_running_it(self) -> None:
        reports = [phone(f"1-dev+{OLD[:8]}", "direct"), phone(f"1 ({SHA[:8]})")]
        self.assertEqual(ios_ship.phone_state(reports, SHA)[:2], (True, False))

    def test_says_when_no_testflight_build_ever_ran(self) -> None:
        _, _, note, _ = ios_ship.phone_state([phone(f"1-dev+{OLD[:8]}", "direct")], SHA)
        self.assertIn("invitation has to be accepted", note)

    def test_dry_runs_and_failures_publish_nothing(self) -> None:
        runs = ios_ship.parse_runs([titled("Dry run", run(3, NEW)), run(2, NEW, conclusion="failure"), run(1, OLD)])
        self.assertEqual([r.kind for r in runs], ["dry", "internal", "internal"])
        self.assertIsNone(ios_ship.published_run(runs, SHA))

    def ship(self, *listings: list[dict], kind: str = "internal", whats_new: str = "") -> mock.Mock:
        answers = [ios_ship.parse_runs(rows) for rows in listings]
        with (
            mock.patch.object(ios_ship, "testflight_runs", side_effect=answers),
            mock.patch.object(ios_ship, "dispatch", return_value="wisp") as dispatch,
            mock.patch.object(ios_ship, "why_queued", return_value="queued"),
            mock.patch.object(ios_ship, "why_failed", return_value="why it failed"),
            mock.patch.object(ios_ship.time, "sleep"),
            mock.patch("builtins.print"),
        ):
            ios_ship.ship(SHA, kind, whats_new)
        return dispatch

    def test_a_build_or_run_that_contains_the_commit_is_not_repeated(self) -> None:
        self.ship([run(1, NEW)]).assert_not_called()
        self.ship([run(1, NEW, "in_progress", "")], [run(1, NEW)]).assert_not_called()

    def test_a_public_beta_serves_the_phone_but_an_internal_build_is_not_a_public_beta(self) -> None:
        public = titled("Public TestFlight", run(1, SHA))
        self.ship([public]).assert_not_called()
        self.ship([run(1, SHA)], [titled("Public TestFlight", run(2, SHA)), run(1, SHA)], kind="public").assert_called_once_with(SHA, "public", "")

    def test_a_dry_run_and_a_tester_note_always_get_a_run_of_their_own(self) -> None:
        dry = [titled("Dry run", run(n, SHA)) for n in (2, 1)]
        self.ship(dry[1:], dry, kind="dry").assert_called_once_with(SHA, "dry", "")
        public = [titled("Public TestFlight", run(n, SHA)) for n in (2, 1)]
        self.ship(public[1:], public, kind="public", whats_new="note").assert_called_once_with(SHA, "public", "note")

    def test_an_older_run_does_not_count_and_a_cancelled_run_is_replaced(self) -> None:
        older = run(1, OLD, "in_progress", "")
        cancelled = run(2, SHA, conclusion="cancelled")
        dispatch = self.ship([older], [run(2, SHA, "queued", ""), older], [cancelled, older], [run(3, SHA), cancelled, older])
        self.assertEqual(dispatch.call_count, 2)
        # A newer commit's run that took its place is followed instead.
        dispatch = self.ship([older], [run(3, NEW, "pending", ""), cancelled, older], [run(3, NEW), cancelled, older])
        self.assertEqual(dispatch.call_count, 1)

    def test_runs_that_keep_being_cancelled_end_in_an_error(self) -> None:
        listings = [[run(n, SHA, conclusion="cancelled") for n in range(count, 0, -1)] for count in range(4)]
        with self.assertRaisesRegex(ios_ship.ShipError, "3 runs were cancelled"):
            self.ship(*listings)

    def test_a_failed_run_is_an_error_only_when_this_ship_waited_for_it(self) -> None:
        failed = run(1, SHA, conclusion="failure")
        with self.assertRaisesRegex(ios_ship.ShipError, "why it failed"):
            self.ship([], [failed])
        self.ship([failed], [run(2, SHA), failed]).assert_called_once()

    def test_wisp_builds_unless_its_runner_is_offline(self) -> None:
        for runner, mac in (("idle", "wisp"), ("busy", "wisp"), ("unreadable (rate limit)", "wisp"), ("offline", "macos-26")):
            with (
                mock.patch.object(ios_ship, "wisp_runner", return_value=runner),
                mock.patch.object(ios_ship, "testflight_runs", side_effect=[[], ios_ship.parse_runs([run(1, SHA, "queued", "")])]),
                mock.patch.object(ios_ship, "sh") as sh,
                mock.patch.object(ios_ship.time, "sleep"),
            ):
                self.assertEqual(ios_ship.dispatch(SHA), mac)
            self.assertIn(f"mac={mac}", sh.call_args.args)

    def test_only_a_run_stranded_on_an_offline_wisp_is_cancelled(self) -> None:
        queued = ios_ship.parse_runs([run(7, SHA, "queued", "")])[0]
        for label, runner, cancelled, words in (
            ("wisp", "busy", False, "its turn on wisp"),
            ("wisp", "unreadable (rate limit)", False, "its turn on wisp"),
            ("wisp", "offline", True, "moving to a GitHub Mac"),
            ("macos-26", "offline", False, "waiting for a GitHub Mac"),
            ("ubuntu-latest", "offline", False, "starting"),
        ):
            with (
                mock.patch.object(ios_ship, "jobs_of", return_value=[{"status": "queued", "labels": [label]}]),
                mock.patch.object(ios_ship, "wisp_runner", return_value=runner),
                mock.patch.object(ios_ship, "sh") as sh,
            ):
                self.assertIn(words, ios_ship.why_queued(queued))
            self.assertEqual(sh.called, cancelled)

    def test_a_failure_names_a_missing_mac_only_when_no_runner_took_the_job(self) -> None:
        failed = ios_ship.parse_runs([run(7, SHA, conclusion="failure")])[0]
        skipped = {"conclusion": "skipped", "runner_name": ""}
        for runner_name, words in (("", "GitHub had no Mac free"), ("wisp", "ended failure")):
            with mock.patch.object(ios_ship, "jobs_of", return_value=[{"conclusion": "failure", "runner_name": runner_name}, skipped]):
                self.assertIn(words, ios_ship.why_failed(failed))


class TestedTest(unittest.TestCase):
    def verdict(self, *rows: tuple[str, str | None], paths: tuple[str, str | None] = ("completed", "success"), before: tuple = ()) -> str:
        """`rows`: the newest run's iOS jobs. `before`: those of an older run of the same commit."""
        answer = [
            {"name": name, "status": status, "conclusion": conclusion, "html_url": "url", "suite": suite}
            for suite, name, (status, conclusion) in (
                *((1, "iOS tests (all)", row) for row in before),
                (2, "iOS changed paths", paths),
                *((2, "iOS tests (all)", row) for row in rows),
            )
        ]
        with mock.patch.object(ios_ship, "sh", return_value=ios_ship.json.dumps(answer)):
            return ios_ship.tested(SHA)[0]

    def test_passed_or_skipped_is_proof_and_anything_unfinished_is_not(self) -> None:
        for word, *rows in (
            ("passed", ("completed", "success")),
            ("passed", ("completed", "skipped")),
            ("failed", ("completed", "failure")),
            ("failed", ("completed", "timed_out")),
            ("running", ("in_progress", None)),
            ("running", ("completed", "success"), ("queued", None)),
            ("untested",),
            ("untested", ("completed", "cancelled")),
        ):
            self.assertEqual(self.verdict(*rows), word)

    def test_the_newest_run_answers_for_the_commit(self) -> None:
        for old in ("cancelled", "failure"):
            self.assertEqual(self.verdict(("completed", "success"), before=(("completed", old),)), "passed")
        self.assertEqual(self.verdict(("completed", "failure"), before=(("completed", "success"),)), "failed")

    def test_a_skip_is_proof_only_when_the_paths_were_compared(self) -> None:
        for word, paths in (("failed", ("completed", "failure")), ("untested", ("completed", "cancelled")), ("running", ("in_progress", None))):
            self.assertEqual(self.verdict(("completed", "skipped"), paths=paths), word)

    def ship(self, *argv: str, results: list[tuple[str, str]], newest: str = SHA) -> tuple[int, mock.Mock]:
        with (
            mock.patch.object(ios_ship, "sh", side_effect=lambda *command: newest if command[-1] == "origin/main" else SHA),
            mock.patch.object(ios_ship, "contains", return_value=True),
            mock.patch.object(ios_ship, "tested", side_effect=results),
            mock.patch.object(ios_ship, "wisp_runner", return_value="busy"),
            mock.patch.object(ios_ship, "ship") as ship,
            mock.patch.object(ios_ship, "report"),
            mock.patch.object(ios_ship.time, "sleep"),
            mock.patch("builtins.print"),
        ):
            return ios_ship.main(["ship", SHA, *argv]), ship

    def test_testflight_gets_only_a_commit_whose_ios_tests_passed(self) -> None:
        for kind in ([], ["--public"]):
            code, ship = self.ship(*kind, results=[("running", "url"), ("passed", "url")])
            self.assertEqual((code, ship.call_count), (0, 1))
            code, ship = self.ship(*kind, results=[("running", "url"), ("failed", "url")])
            self.assertEqual((code, ship.call_count), (1, 0))

    def test_a_commit_ci_dropped_for_a_newer_one_ships_inside_it(self) -> None:
        code, ship = self.ship(results=[("running", "url"), ("untested", "cancelled"), ("running", "url"), ("passed", "url")], newest=NEW)
        self.assertEqual((code, ship.call_args.args[0]), (0, NEW))

    def test_an_untested_commit_that_is_still_the_newest_waits(self) -> None:
        code, ship = self.ship(results=[("untested", "none"), ("running", "url"), ("passed", "url")])
        self.assertEqual((code, ship.call_args.args[0]), (0, SHA))

    def test_a_dry_run_publishes_nothing_and_does_not_wait(self) -> None:
        code, ship = self.ship("--dry-run", results=[])
        self.assertEqual((code, ship.call_count), (0, 1))


class ContainsTest(unittest.TestCase):
    def test_a_commit_landed_since_the_last_fetch_is_fetched(self) -> None:
        asked = [mock.Mock(returncode=128), mock.Mock(returncode=0)]
        with mock.patch.object(ios_ship.subprocess, "run", side_effect=asked), mock.patch.object(ios_ship, "sh") as sh:
            self.assertTrue(ios_ship.contains(NEW, SHA))
        self.assertEqual(sh.call_args.args[:2], ("git", "fetch"))


if __name__ == "__main__":
    unittest.main()
