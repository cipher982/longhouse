"""A provider-side failure is shown to the person as a failure, with the provider's own words, in every mode.

``error_<class>`` (Shadow, Helm and Console cells): the scripted model answers the cell's first message the way the
provider's vendor answers a failure of that class (``scripted_model_server.PROVIDER_ERRORS``): ``auth`` (the key was
rejected), ``quota`` (out of credits), ``rate_limit``, ``model`` (no such model), ``server`` (the vendor is down) and
``network`` (the connection drops). The error carries a marker, ``TTERRMSG<nonce>``, in the message the provider gets.

On 2026-12-08 a Codex Console session whose OpenAI key had no credits showed "Done" with no reply and no error. A
person whose key runs out, is rate limited or is signed out must instead see:

- ``timeline``: the failure on the session's timeline, in the workspace a web or iOS client reads, as a row carrying
  the vendor's message (the marker) or the API error the provider reported in its own words;
- ``state`` (Helm and Console): the session's served headline says it failed (``presentation.primary`` with the
  ``blocked`` tone), never an idle or finished state;
- ``recovers`` (Helm and Console): once the provider works again, the next message is answered and the headline
  leaves the failure.

Shadow has no control path, so a Shadow cell is judged on the timeline only: a transcript that records a provider error
renders it. A provider that retries a class (``rate_limit``, ``server``, ``network``) gets the same answer on every
retry, so the cell sees what a person sees once the provider gives up.

``error_crash``: the provider dies mid-turn. The scripted model holds its reply to the first message open, and the
cell kills (SIGKILL) every provider process working in the cell's folder while it waits. The person must see that the
agent stopped unexpectedly, on the timeline and in the headline, never "Done"; a Console session's next message
starts the provider again and is answered. A Helm or Shadow provider is gone with its terminal, so those cells have no
recovery stage.

Cursor has no scripted model (its CLI talks only to Cursor's servers; its cells run a fake), so its error cells are
``not_measurable``.
"""

from __future__ import annotations

import contextlib
import json
import os
import secrets
import shutil
import signal
import sys
import time
from collections.abc import Callable
from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import Any

from zerg.qa.pty_session import ProviderPtySession
from zerg.qa.scripted_model_server import PROVIDER_ERRORS
from zerg.qa.terminal_truth_command import _helm_argv
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_providers import PROVIDERS
from zerg.qa.terminal_truth_providers import ProviderDriver
from zerg.qa.terminal_truth_providers import _version
from zerg.qa.terminal_truth_pty import COLUMNS
from zerg.qa.terminal_truth_pty import ROWS
from zerg.qa.terminal_truth_pty import _tail_text
from zerg.qa.terminal_truth_pty import _wait_ready
from zerg.qa.terminal_truth_scenarios import _create_console_session
from zerg.qa.terminal_truth_scenarios import build_pass
from zerg.qa.terminal_truth_scenarios import stop_pass
from zerg.qa.terminal_truth_verdicts import CellSpec

CRASH = "crash"
SCENARIOS = (*(f"error_{error}" for error in PROVIDER_ERRORS), f"error_{CRASH}")
# What each vendor says, after the marker. The words are the vendors' own, so a provider that classifies by text
# (Codex reads `insufficient_quota`, Claude reads "credit balance") takes the path it takes in the field.
MESSAGES = {
    "auth": "Incorrect API key provided. You can find your API key in your account settings.",
    "quota": "You exceeded your current quota, please check your plan and billing details.",
    "rate_limit": "Rate limit reached for requests. Please try again later.",
    "model": "The model `mock-model` does not exist or you do not have access to it.",
    "server": "The server had an error while processing your request. Sorry about that!",
    "network": "connection dropped",
}
# Long enough that the provider is still waiting on the reply when the cell kills it.
CRASH_HOLD_S = 900.0
MODEL_WAIT_S = 90.0  # the first message to the model answering it with the failure
# The failure to the timeline and the headline. A class the provider retries is shown once the provider gives up, which
# for Claude is ten retries with backoff.
# Claude retries a rejected key ten times too (its StopFailure fires after the last), about three minutes.
SHOWN_WAIT_S = {"auth": 300.0, "rate_limit": 240.0, "server": 240.0, "network": 240.0}
SHOWN_WAIT_DEFAULT_S = 90.0
RECOVER_WAIT_S = 300.0  # a provider that retries the failure (Antigravity: nine attempts) answers once it gives up
# What the served headline must not say once a provider failed: that the agent is fine and waiting, or finished.
NOT_A_FAILURE = {"idle", "ready", "no_recent_activity", "activity_unknown", "thinking", "executing", "starting"}


@dataclass
class ErrorPlan:
    spec: CellSpec
    nonce: str
    error: str
    turns: list[dict[str, Any]]
    not_measured: str = ""

    @property
    def first(self) -> str:
        return f"TTERR{self.nonce} say hello"

    @property
    def after(self) -> str:
        return f"TTAFTER{self.nonce} are you back"

    @property
    def marker(self) -> str:
        return f"TTERRMSG{self.nonce}"

    def turn_id(self, name: str) -> str:
        return f"{self.spec.key}:{self.spec.scenario}:{name}"


# Cursor's cells run a fake cursor-agent with no model behind it, so nothing can answer its turn with a vendor failure.
# Its `turn_ended` error is read by the engine (pipeline::source tests) and shown like every provider's.
NOT_MEASURABLE = {"cursor": "cursor-agent talks only to Cursor's servers; its cells run a fake with no model to fail"}
# Longhouse runs no Shadow provider: it reads a transcript, so a provider killed mid-turn looks the same as a person
# closing their terminal mid-turn. A crash is judged where Longhouse owns the process (Helm, Console).
SHADOW_CRASH_NOT_MEASURABLE = "Longhouse does not run a Shadow provider, so it cannot tell a killed one from a closed terminal"


def plan_error_cell(spec: CellSpec) -> ErrorPlan:
    nonce = secrets.token_hex(3)
    error = spec.scenario.removeprefix("error_")
    if error not in (*PROVIDER_ERRORS, CRASH):
        raise ValueError(f"unknown provider error scenario {spec.scenario!r}")
    if spec.provider in NOT_MEASURABLE:
        return ErrorPlan(spec, nonce, error, [], not_measured=NOT_MEASURABLE[spec.provider])
    if error == CRASH and spec.mode == "shadow":
        return ErrorPlan(spec, nonce, error, [], not_measured=SHADOW_CRASH_NOT_MEASURABLE)
    plan = ErrorPlan(spec, nonce, error, [])
    # agy appends its own context after the person's message (antigravity_scripted_lane.py).
    scope = "any_user" if spec.provider == "antigravity" else "latest"
    failing_turn: dict[str, Any] = (
        # Answered so slowly the provider is still waiting when it dies.
        {"reply": f"TTNEVER{nonce} too late", "pace": {"initial_delay": CRASH_HOLD_S, "rate": 5}}
        if error == CRASH
        else {"error": error, "error_message": f"{plan.marker} {MESSAGES[error]}"}
    )
    plan.turns = [
        # Newest first: the recovery request still carries the failed message in its history.
        {"id": plan.turn_id("after"), "match": f"TTAFTER{nonce}", "match_scope": scope, "reply": f"TTAFTEROK{nonce} yes"},
        {"id": plan.turn_id("fail"), "match": f"TTERR{nonce}", "match_scope": scope, **failing_turn},
    ]
    return plan


def provider_processes(
    folder: Path, *, exclude: Sequence[str], home: Path | None = None, binary: str | None = None
) -> list[tuple[int, str]]:
    """The provider's processes, other than Longhouse's own (the launcher, the engine).

    One working in the cell's folder, or the provider's own binary running under the cell's HOME (Codex's Console
    app-server works from its own folder).
    """

    found: list[tuple[int, str]] = []
    excluded = {Path(path).name for path in exclude} | {"longhouse", "longhouse-engine"}
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        with contextlib.suppress(OSError):
            argv = [part for part in (entry / "cmdline").read_bytes().split(b"\0") if part]
            if not argv or Path(argv[0].decode(errors="replace")).name in excluded:
                continue
            in_folder = os.readlink(entry / "cwd") == str(folder)
            in_home = (
                home is not None
                and binary is not None
                and Path(argv[0].decode(errors="replace")).name == Path(binary).name
                and f"HOME={home}".encode() in (entry / "environ").read_bytes().split(b"\0")
            )
            if in_folder or in_home:
                found.append((int(entry.name), " ".join(part.decode(errors="replace") for part in argv)[:300]))
    return found


def kill_provider(folder: Path, *, exclude: Sequence[str], home: Path | None = None, binary: str | None = None) -> list[tuple[int, str]]:
    """SIGKILL every provider process of the cell: the provider crashed."""

    killed = []
    for pid, command in provider_processes(folder, exclude=exclude, home=home, binary=binary):
        with contextlib.suppress(ProcessLookupError):
            os.kill(pid, signal.SIGKILL)
            killed.append((pid, command))
    return killed


def _wait(predicate: Callable[[], bool], seconds: float) -> bool:
    deadline = time.monotonic() + seconds
    while time.monotonic() < deadline:
        if predicate():
            return True
        time.sleep(0.5)
    return predicate()


def workspace(api: RuntimeApi, sid: str) -> dict[str, Any]:
    """The workspace a web or iOS client reads: the timeline rows and the served session state."""

    status, body = api.get(f"/api/timeline/sessions/{sid}/workspace", browser=True)
    if status != 200:
        # Kept so a failed cell says why there was nothing to read.
        return {"http_status": status, "http_body": str(body)[:300]}
    with contextlib.suppress(ValueError):
        value = json.loads(body)
        return value if isinstance(value, dict) else {}
    return {}


def timeline_rows(view: dict[str, Any]) -> list[dict[str, Any]]:
    rows = []
    for item in (view.get("projection") or {}).get("items") or []:
        event = item.get("event") if isinstance(item, dict) else None
        if isinstance(event, dict):
            rows.append(event)
    return rows


def failure_rows(plan: ErrorPlan, view: dict[str, Any]) -> list[dict[str, Any]]:
    """Timeline rows that show the failure in the provider's own words.

    A row carrying the vendor's message (the marker), or the API error the provider reported in place of it: providers
    reword what their vendor said (Codex says "Quota exceeded. Check your plan and billing details.", Claude "Credit
    balance is too low"), and those words are the provider's own.
    """

    if plan.error == CRASH:
        # A crash has no vendor message: the row must say the provider crashed.
        return [row for row in timeline_rows(view) if (row.get("api_error") or {}).get("failure_class") == CRASH]
    return [row for row in timeline_rows(view) if plan.marker in json.dumps(row) or row.get("api_error")]


def primary(view: dict[str, Any]) -> dict[str, Any]:
    state = (view.get("session") or {}).get("session_state") or {}
    return (state.get("presentation") or {}).get("primary") or {}


def shows_failure(view: dict[str, Any]) -> bool:
    head = primary(view)
    return head.get("tone") == "blocked" and head.get("key") not in NOT_A_FAILURE


def summary(view: dict[str, Any], plan: ErrorPlan) -> dict[str, Any]:
    state = (view.get("session") or {}).get("session_state") or {}
    rows = timeline_rows(view)
    return {
        **({"http_status": view["http_status"], "http_body": view.get("http_body")} if "http_status" in view else {}),
        "primary": primary(view),
        "run": state.get("run"),
        "activity": {k: (state.get("activity") or {}).get(k) for k in ("state", "raw_kind", "source")},
        "rows": [
            {
                "role": row.get("role"),
                "kind": row.get("interaction_kind"),
                "text": str(row.get("content_text") or "")[:200],
                "has_marker": plan.marker in json.dumps(row),
                "api_error": row.get("api_error"),
            }
            for row in rows[-12:]
        ],
    }


def provider_records(home: Path, since: float, *, limit: int = 8) -> dict[str, list[str]]:
    """What the provider itself wrote during the cell: the last records of each transcript it touched.

    A failed cell carries these so the next reader sees how the provider recorded the failure (Codex puts it on
    `task_complete`, Claude writes an `isApiErrorMessage` reply, OpenCode sets `error` on the message row) without
    rerunning it.
    """

    records: dict[str, list[str]] = {}
    with contextlib.suppress(OSError):
        for path in sorted(home.rglob("*")):
            with contextlib.suppress(OSError):
                if not path.is_file() or path.stat().st_mtime < since:
                    continue
                if path.suffix == ".jsonl":
                    lines = path.read_text(errors="replace").splitlines()[-limit:]
                    records[str(path.relative_to(home))] = [line[:1500] for line in lines]
                elif path.name == "opencode.db":
                    import sqlite3

                    with contextlib.closing(sqlite3.connect(f"file:{path}?mode=ro", uri=True)) as db:
                        rows = [
                            f"message {mid}: {data}"
                            for mid, data in db.execute("select id, data from message order by time_created desc limit 4")
                        ]
                        rows += [
                            f"part of {mid}: {data}"
                            for mid, data in db.execute("select message_id, data from part order by time_created desc limit 6")
                        ]
                    records[str(path.relative_to(home))] = [row[:1500] for row in rows]
    return records


def _open_session(pas: Any, plan: ErrorPlan, api: RuntimeApi, workspace_dir: Path, recording: Path, timing: Path, drivers, ready_timeout):
    """Start the cell's session and send its first message: typed at the terminal (Shadow, Helm) or a Console turn."""

    provider, mode = plan.spec.provider, plan.spec.mode
    binary = pas.binaries[provider]
    if mode == "console":
        sid = str(_create_console_session(api, provider, pas.shipper.machine_name, workspace_dir)["session_id"])
        api.pinned_sessions = [sid]
        status, body = api.post_raw(
            f"/api/agents/sessions/{sid}/turns", {"message": plan.first, "client_request_id": f"tt-{secrets.token_hex(4)}"}
        )
        if status >= 300:
            raise RuntimeError(f"the Console turn was refused: HTTP {status} {body[:300]}")
        return None, sid
    driver = drivers[provider]
    argv = driver.argv(Path(binary), workspace_dir) if mode == "shadow" else _helm_argv(pas, provider, workspace_dir, binary)
    session = ProviderPtySession.start(
        argv=argv,
        cwd=workspace_dir,
        env=pas.provider_environments[provider],
        terminal_path=recording,
        timing_path=timing,
        rows=ROWS,
        columns=COLUMNS,
    )
    _wait_ready(session, recording, timing, driver.ready_text, ready_timeout, driver.answers)
    session.submit_line(plan.first)
    return session, None


def run_error_cell_in(pas: Any, plan: ErrorPlan, *, ready_timeout: float, drivers: dict[str, ProviderDriver]) -> dict[str, Any]:
    spec = plan.spec
    provider, mode = spec.provider, spec.mode
    out: dict[str, Any] = {
        "cell": spec.key,
        "provider": provider,
        "mode": mode,
        "scenario": spec.scenario,
        "nonce": plan.nonce,
        "provider_version": _version(pas.binaries[provider]),
        "engine_version": _version(str(pas.engine)),
    }
    workspace_dir = pas.root / "w" / provider / f"{mode}-{plan.nonce}"
    workspace_dir.mkdir(parents=True)
    recording = pas.root / f"terminal-{provider}-{spec.scenario}.raw"
    timing = pas.root / f"terminal-{provider}-{spec.scenario}.timing"
    api = RuntimeApi(pas.host.url, pas.host.token, workspace=workspace_dir, device_id=pas.host.device_id)
    session: ProviderPtySession | None = None
    checks: list[tuple[str, str, bool, str]] = []
    started = time.monotonic()
    started_wall = time.time()
    served = pas.model.served_requests
    view: dict[str, Any] = {}
    try:
        session, sid = _open_session(pas, plan, api, workspace_dir, recording, timing, drivers, ready_timeout)
        # A crash cell's reply is held open, so its request is only ever received, never served.
        reached = pas.model.received_requests if plan.error == CRASH else served
        failed = _wait(lambda: reached([plan.turn_id("fail")]) >= 1, MODEL_WAIT_S)
        checks.append(("model_failed", f"the model answers the first message with a {plan.error} failure", failed, ""))
        if not failed:
            raise RuntimeError("the first message never reached the model")
        out["model_requests"] = reached([plan.turn_id("fail")])
        if plan.error == CRASH:
            killed = kill_provider(
                workspace_dir, exclude=[str(pas.engine), sys.executable], home=pas.home, binary=str(pas.binaries[provider])
            )
            out["killed"] = killed
            checks.append(("killed", "the provider is killed mid-turn", bool(killed), f"{len(killed)} process(es): {killed}"))
            if not killed:
                raise RuntimeError("no provider process was working in the cell's folder")

        def find_session() -> bool:
            nonlocal sid
            if sid is None:
                ids = api.session_ids(fresh=True)
                sid = next((s for s in ids if s in api.launched_sessions), None) if mode == "helm" else (ids[0] if ids else None)
            return sid is not None

        if not _wait(find_session, SHOWN_WAIT_DEFAULT_S):
            raise RuntimeError("the Runtime Host never listed the cell's session")
        out["session_id"] = sid
        wait_s = SHOWN_WAIT_S.get(plan.error, SHOWN_WAIT_DEFAULT_S)

        def failure_shown() -> bool:
            nonlocal view
            view = workspace(api, str(sid))
            return bool(failure_rows(plan, view)) and ((mode == "shadow" and plan.error != CRASH) or shows_failure(view))

        shown = _wait(failure_shown, wait_s)
        out["after_failure"] = summary(view, plan)
        rows = failure_rows(plan, view)
        checks.append(
            (
                "timeline",
                "the timeline shows the failure with the provider's own message",
                bool(rows),
                f"{len(rows)} failure row(s): {[str(r.get('content_text') or '')[:160] for r in rows]}",
            )
        )
        # Shadow has no control path, so its headline is only judged when the provider died: a crash is not "Done".
        judge_state = mode != "shadow" or plan.error == CRASH
        # A provider that crashed in a terminal took the terminal with it: only Console can send again.
        judge_recovery = mode == "console" or (mode == "helm" and plan.error != CRASH)
        if judge_state:
            head = primary(view)
            checks.append(
                (
                    "state",
                    "the session's headline says it failed, not idle or done",
                    shows_failure(view),
                    f"primary={head.get('key')!r} label={head.get('label')!r} tone={head.get('tone')!r}",
                )
            )
        if judge_recovery:
            # The provider works again: the next message is answered and the headline moves off the failure.
            if mode == "console":
                status, body = api.post_raw(
                    f"/api/agents/sessions/{sid}/turns", {"message": plan.after, "client_request_id": f"tt-{secrets.token_hex(4)}"}
                )
                if status >= 300:
                    raise RuntimeError(f"the second Console turn was refused: HTTP {status} {body[:300]}")
            else:
                assert session is not None
                session.submit_line(plan.after)
            answered = _wait(lambda: served([plan.turn_id("after")]) >= 1, RECOVER_WAIT_S)

            def recovered() -> bool:
                nonlocal view
                view = workspace(api, str(sid))
                replied = any(f"TTAFTEROK{plan.nonce}" in str(r.get("content_text") or "") for r in timeline_rows(view))
                return replied and not shows_failure(view)

            back = answered and _wait(recovered, RECOVER_WAIT_S)
            out["after_recovery"] = summary(view, plan)
            head = primary(view)
            checks.append(
                (
                    "recovers",
                    "the next message is answered and the headline leaves the failure",
                    back,
                    f"model_answered={answered} primary={head.get('key')!r} label={head.get('label')!r}",
                )
            )
        del shown
    except Exception as exc:  # noqa: BLE001 - becomes the cell's failure reason
        out["error"] = f"{type(exc).__name__}: {exc}"
    finally:
        if session is not None:
            session.close()
    out["checks"] = [{"stage": stage, "check": name, "ok": ok, "detail": detail} for stage, name, ok, detail in checks]
    failed_check = next(((stage, name, detail) for stage, name, ok, detail in checks if not ok), None)
    out["outcome"] = "pass" if failed_check is None and "error" not in out and checks else "fail"
    if out["outcome"] == "fail":
        out["first_failed_stage"] = failed_check[0] if failed_check else "harness"
        out["reason"] = "; ".join(x for x in (out.get("error"), f"{failed_check[1]}: {failed_check[2]}" if failed_check else None) if x)
        if recording.exists():
            out["last_screen"] = _tail_text(recording)
        out["provider_records"] = provider_records(pas.home, started_wall)
    out["cell_wall_s"] = time.monotonic() - started
    return out


def run_error_suite(
    specs: Sequence[CellSpec],
    *,
    engine: Path,
    longhouse_cli: Path | None = None,
    keep: bool = False,
    ready_timeout: float = 120.0,
    drivers: dict[str, ProviderDriver] | None = None,
    host_environment: dict[str, str] | None = None,
    engine_environment: dict[str, str] | None = None,
    log: Callable[[str], None] = lambda _m: None,
) -> list[dict[str, Any]]:
    """Run each provider-error cell in a pass of its own (one host, engine, HOME and scripted model per cell)."""

    drivers = drivers or PROVIDERS
    cli = longhouse_cli or (Path(shutil.which("longhouse")) if shutil.which("longhouse") else None)
    results: list[dict[str, Any]] = []
    for spec in specs:
        plan = plan_error_cell(spec)
        row = {"cell": spec.key, "provider": spec.provider, "mode": spec.mode, "scenario": spec.scenario}
        if plan.not_measured:
            results.append({**row, "outcome": "not_measurable", "reason": plan.not_measured})
            continue
        try:
            pas = build_pass(
                [spec],
                {spec.key: plan},  # type: ignore[dict-item]
                engine=engine,
                cli=cli,
                host_environment=host_environment,
                engine_environment=engine_environment,
                log=log,
            )
        except Exception as exc:  # noqa: BLE001
            results.append({**row, "outcome": "fail", "reason": f"pass setup failed: {type(exc).__name__}: {exc}"})
            continue
        try:
            log(f"running {spec.key} {spec.scenario}")
            results.append(run_error_cell_in(pas, plan, ready_timeout=ready_timeout, drivers=drivers))
        finally:
            stop_pass(pas, keep)
    return results


def render_error(results: Sequence[dict[str, Any]]) -> str:
    lines = []
    for r in results:
        lines.append(f"{r['cell']}:{r['scenario']}  {r['outcome'].upper()}  {r.get('reason') or ''}".rstrip())
        for check in r.get("checks") or []:
            lines.append(f"  {'ok  ' if check['ok'] else 'FAIL'} {check['check']}: {check['detail']}")
        for key in ("after_failure", "after_recovery"):
            if key in r:
                lines.append(f"  {key}: {json.dumps(r[key])[:1500]}")
    return "\n".join(lines)
