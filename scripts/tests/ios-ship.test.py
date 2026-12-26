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


def beta(run_id: int, sha: str, status: str) -> dict:
    return {**run(run_id, sha, status, ""), "displayTitle": f"Public TestFlight {sha}"}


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
        dry = {**run(3, NEW), "displayTitle": f"Dry run {NEW}"}
        runs = ios_ship.parse_runs([dry, run(2, NEW, conclusion="failure"), run(1, OLD)])
        self.assertEqual([r.id for r in runs], [2, 1])
        self.assertIsNone(ios_ship.published_run(runs, SHA))

    def ship(self, *listings: list[dict]) -> mock.Mock:
        answers = [ios_ship.parse_runs(rows) for rows in listings]
        with (
            mock.patch.object(ios_ship, "testflight_runs", side_effect=answers),
            mock.patch.object(ios_ship, "dispatch") as dispatch,
            mock.patch.object(ios_ship.time, "sleep"),
            mock.patch("builtins.print"),
        ):
            ios_ship.ship(SHA)
        return dispatch

    def test_a_build_or_run_that_contains_the_commit_is_not_repeated(self) -> None:
        self.ship([run(1, NEW)]).assert_not_called()
        self.ship([run(1, NEW, "in_progress", "")], [run(1, NEW)]).assert_not_called()

    def test_an_older_run_does_not_count_and_a_replaced_run_hands_over(self) -> None:
        older = run(1, OLD, "in_progress", "")
        replaced = run(2, SHA, conclusion="cancelled")
        dispatch = self.ship(
            [older],
            [run(2, SHA, "pending", ""), older],
            [run(3, NEW, "pending", ""), replaced, older],
            [run(3, NEW), replaced, run(1, OLD)],
        )
        dispatch.assert_called_once_with(SHA)

    def test_a_failed_run_is_an_error(self) -> None:
        with self.assertRaisesRegex(ios_ship.ShipError, "ended failure"):
            self.ship([], [run(1, SHA, conclusion="failure")])

    def test_a_run_another_agent_is_moving_to_wisp_is_waited_for(self) -> None:
        cancelled = run(1, SHA, conclusion="cancelled")
        waiting = run(1, SHA, "pending", "")
        self.ship([waiting], [waiting], [cancelled], [run(2, SHA, "in_progress", ""), cancelled], [run(2, SHA), cancelled]).assert_not_called()
        with self.assertRaisesRegex(ios_ship.ShipError, "ended cancelled"):
            self.ship([waiting], [cancelled], [cancelled])

    def move(self, rows: list[dict], *, waited: float = 301, runner: str = "online") -> tuple[str | None, mock.Mock, mock.Mock]:
        runs = ios_ship.parse_runs(rows)
        with (
            mock.patch.object(ios_ship, "github_mac_wait", return_value=waited),
            mock.patch.object(ios_ship, "wisp_runner", return_value=runner),
            mock.patch.object(ios_ship, "sh") as sh,
            mock.patch.object(ios_ship, "dispatch") as dispatch,
        ):
            return ios_ship.move_to_wisp(runs, ios_ship.active_run(runs, SHA)), sh, dispatch

    def test_wisp_builds_what_github_has_no_mac_for(self) -> None:
        said, sh, dispatch = self.move([run(7, SHA, "queued", "")])
        self.assertIn("building on wisp", said)
        self.assertEqual(sh.call_args.args[:4], ("gh", "run", "cancel", "7"))
        dispatch.assert_called_once_with(SHA, "wisp")

    def test_a_short_wait_a_public_beta_and_an_unreachable_wisp_leave_the_run_alone(self) -> None:
        for rows, kwargs, words in (
            ([run(7, SHA, "queued", "")], {"waited": 60}, None),
            ([run(7, SHA, "in_progress", "")], {}, None),
            ([beta(7, SHA, "queued")], {}, "public beta"),
            ([run(7, SHA, "queued", "")], {"runner": "offline"}, "wisp runner is offline"),
        ):
            said, sh, dispatch = self.move(rows, **kwargs)
            self.assertEqual(said is None, words is None)
            self.assertIn(words or "", said or "")
            sh.assert_not_called()
            dispatch.assert_not_called()

    def test_a_stuck_older_run_makes_way_for_the_newer_one_behind_it(self) -> None:
        _, sh, dispatch = self.move([run(8, NEW, "pending", ""), run(7, SHA, "queued", "")])
        self.assertEqual(sh.call_args.args[3], "7")
        dispatch.assert_not_called()

    def test_only_a_job_that_asked_github_for_a_mac_waits_for_one(self) -> None:
        job = {"status": "queued", "labels": ["macos-26"], "created_at": "2026-12-26T22:22:21Z"}
        queued = ios_ship.parse_runs([run(7, SHA, "queued", "")])[0]
        now = ios_ship.datetime.fromisoformat("2026-12-26T22:28:21+00:00").timestamp()
        for change, expected in (({}, 360), ({"labels": ["wisp"]}, 0), ({"status": "in_progress"}, 0)):
            with (
                mock.patch.object(ios_ship, "sh", return_value=ios_ship.json.dumps([{**job, **change}])),
                mock.patch.object(ios_ship.time, "time", return_value=now),
            ):
                self.assertEqual(ios_ship.github_mac_wait(queued), expected)


if __name__ == "__main__":
    unittest.main()
