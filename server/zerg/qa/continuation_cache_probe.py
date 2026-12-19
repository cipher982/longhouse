#!/usr/bin/env python3
"""Does a provider's prompt cache survive a Console session moving to another machine?

One scratch Runtime Host, two Machine Agents (machine A and machine B, each its own HOME and its own scripted model
that keeps every request body), one stock provider CLI. The probe runs, through the product API only:

  A1, A2   two Console turns on machine A (the same-machine baseline: each turn is a fresh provider process)
  B1       ``POST /api/sessions/{id}/continuations`` to machine B, the first turn there
  B2       one more turn on machine B

and then compares, in the order a provider's prompt cache reads a request (tools, system, then history), how much of
the previous request each request repeats byte for byte. A cache hit needs that prefix to be identical, so
``A1 -> A2`` is what a normal turn keeps, ``A2 -> B1`` is what the move keeps, and ``B1 -> B2`` shows the new machine
settled. Identity fields a provider uses to route its cache (Codex ``prompt_cache_key``) are compared too.

``--same-cwd`` points machine B at machine A's folder path (both machines are this host), which separates what the
folder costs from what the move itself costs. HOME paths always differ between the two Machine Agents.

    PYTHONPATH=server python -m zerg.qa.continuation_cache_probe --provider codex --engine <longhouse-engine> \
        --longhouse-cli <longhouse> --out /tmp/cache-probe

The scripted model is not a real provider: this measures what the CLI sends, which is what decides a cache hit, not
whether a provider's servers then serve one.
"""

from __future__ import annotations

import argparse
import contextlib
import json
import os
import secrets
import shutil
import sys
import time
from pathlib import Path
from typing import Any

from zerg.qa.scripted_model_server import Pacing
from zerg.qa.terminal_truth_lanes import RuntimeApi
from zerg.qa.terminal_truth_providers import ScratchRuntimeHost
from zerg.qa.terminal_truth_scenarios import CellPlan
from zerg.qa.terminal_truth_scenarios import _create_console_session
from zerg.qa.terminal_truth_scenarios import build_pass
from zerg.qa.terminal_truth_scenarios import stop_pass
from zerg.qa.terminal_truth_verdicts import CellSpec

STEPS = ("A1", "A2", "B1", "B2")
TURN_WAIT_S = 120.0

# Whether a move to another machine keeps the whole prompt prefix, per provider, measured with this probe on
# 2026-12-19 (both machines Linux, the same folder path, different HOME). True is a promise a regression breaks; False
# says why it cannot hold today. A provider whose result changes fails the cell until this table says so.
MOVE_KEEPS_PREFIX: dict[str, tuple[bool, str]] = {
    # Claude Code saves its system prompt and environment message in the transcript and resends them on resume.
    "claude": (True, "system prompt and environment message are replayed from the transcript"),
    # Codex replays its developer and environment items and keeps prompt_cache_key (the session id) on the copy.
    "codex": (True, "history items and prompt_cache_key carry over; only Responses item ids are regenerated"),
    "omp": (True, "system prompt has no machine values; the new folder is appended as a reminder"),
    # Both rebuild their system prompt on every request: the folder path (and OpenCode's platform and date) are in it.
    "opencode": (True, "only with the same folder path and platform; the system prompt names both"),
    "pi": (True, "only with the same folder path; the system prompt names it"),
    # agy writes the conversation id, HOME paths, workspace list and OS into its system instruction, and a restore
    # always mints a new conversation id (fork_staging::stage_antigravity_fork), so the move misses from token 0.
    "antigravity": (False, "system instruction carries the new conversation id, HOME paths and OS"),
}


def _strip(value: Any) -> Any:
    if isinstance(value, dict):
        return {k: _strip(v) for k, v in value.items() if k != "cache_control"}
    if isinstance(value, list):
        return [_strip(v) for v in value]
    return value


def _text_block(content: Any) -> Any:
    # Anthropic reads a string content and a single text block the same way.
    return [{"type": "text", "text": content}] if isinstance(content, str) else content


def _without_item_id(item: Any) -> Any:
    # A Responses input item's `id` names the item; it is not part of the text the model reads. A copied rollout
    # regenerates these ids, so comparing them would call every move a miss. (Not verified against OpenAI's servers.)
    return {k: v for k, v in item.items() if k != "id"} if isinstance(item, dict) else item


def segments(path: str, payload: dict[str, Any]) -> list[tuple[str, Any]]:
    """The units of a request in the order a provider's cache reads them."""

    if "/v1/messages" in path:
        system = payload.get("system")
        units: list[tuple[str, Any]] = [("tools", _strip(payload.get("tools")))]
        units += [(f"system[{i}]", _strip(b)) for i, b in enumerate(system)] if isinstance(system, list) else [("system", system)]
        return units + [
            (f"messages[{i}]", {"role": m.get("role"), "content": _strip(_text_block(m.get("content")))})
            for i, m in enumerate(payload.get("messages") or [])
        ]
    if "/v1/responses" in path:
        return [("instructions", payload.get("instructions")), ("tools", payload.get("tools"))] + [
            (f"input[{i}]", _without_item_id(item)) for i, item in enumerate(payload.get("input") or [])
        ]
    if "chat/completions" in path:
        return [("tools", payload.get("tools"))] + [(f"messages[{i}]", _strip(m)) for i, m in enumerate(payload.get("messages") or [])]
    return [("systemInstruction", payload.get("systemInstruction")), ("tools", payload.get("tools"))] + [
        (f"contents[{i}]", c) for i, c in enumerate(payload.get("contents") or [])
    ]


def compare(previous: dict[str, Any], current: dict[str, Any]) -> dict[str, Any]:
    a, b = segments(previous["path"], previous["payload"]), segments(current["path"], current["payload"])
    kept = 0
    for (la, va), (lb, vb) in zip(a, b, strict=False):
        if la != lb or va != vb:
            break
        kept += 1
    chars = lambda units: sum(len(json.dumps(v)) for _, v in units)  # noqa: E731
    out: dict[str, Any] = {
        "units_kept": kept,
        "units_before": len(a),
        "chars_kept": chars(a[:kept]),
        "chars_before": chars(a),
        "whole_prefix_kept": kept == len(a),
    }
    if kept < len(a):
        label, before = a[kept]
        after = b[kept][1] if kept < len(b) else None
        out["first_change"] = label
        out["before"] = json.dumps(before, sort_keys=True)
        out["after"] = json.dumps(after, sort_keys=True)
    for key in ("prompt_cache_key",):
        if key in previous["payload"] or key in current["payload"]:
            out[key] = {"before": previous["payload"].get(key), "after": current["payload"].get(key)}
    return out


def _main_requests(dump_dir: Path, marker: str) -> list[dict[str, Any]]:
    """The request bodies whose latest user text is this step's marker, oldest first (side calls carry no tools)."""

    rows = []
    for path in sorted(dump_dir.glob("*.json")):
        with contextlib.suppress(ValueError, OSError):
            row = json.loads(path.read_text())
            payload = row.get("payload") or {}
            # The oldest request carrying the marker is the one its turn opened with (later ones resend it as history).
            if payload.get("tools") and marker in json.dumps(payload):
                rows.append(row)
    return rows


def _wait_request(dump_dir: Path, marker: str, timeout: float = TURN_WAIT_S) -> dict[str, Any]:
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        rows = _main_requests(dump_dir, marker)
        if rows:
            return rows[0]
        time.sleep(0.5)
    raise RuntimeError(f"no model request carried {marker} within {timeout:.0f}s ({dump_dir})")


def _turn(api: RuntimeApi, sid: str, text: str) -> dict[str, Any]:
    request_id = f"cq-{secrets.token_hex(5)}"
    deadline = time.monotonic() + 60
    while True:
        status, body = api.post_raw(f"/api/agents/sessions/{sid}/turns", {"message": text, "client_request_id": request_id})
        if status < 300:
            return {"client_request_id": request_id, **json.loads(body)}
        if time.monotonic() > deadline or status not in (409, 429, 503):
            raise RuntimeError(f"turn on {sid} refused: HTTP {status} {body[:400]}")
        time.sleep(0.5)


def _wait_terminal(api: RuntimeApi, sid: str, text: str, request_id: str, timeout: float = TURN_WAIT_S) -> str:
    deadline = time.monotonic() + timeout
    state = "?"
    while time.monotonic() < deadline:
        status, body = api.post_raw(f"/api/agents/sessions/{sid}/turns", {"message": text, "client_request_id": request_id})
        if status < 300:
            state = str(json.loads(body).get("state") or "")
            if state in {"completed", "failed", "cancelled"}:
                return state
        time.sleep(0.5)
    raise RuntimeError(f"turn {request_id} on {sid} never finished (last state {state})")


def _wait_session_idle(api: RuntimeApi, sid: str, timeout: float = TURN_WAIT_S) -> None:
    # A continuation's first turn was not created by a client request this probe can replay, so wait on the session.
    deadline = time.monotonic() + timeout
    while time.monotonic() < deadline:
        status, body = api.get(f"/api/agents/sessions/{sid}")
        if status < 300:
            data = json.loads(body)
            blob = json.dumps(data)
            if '"active_turn"' not in blob or '"active_turn": null' in blob:
                phase = str(data.get("phase") or data.get("state") or (data.get("runtime") or {}).get("phase") or "")
                if phase not in {"running", "starting", "active", "thinking"}:
                    return
        time.sleep(0.5)


def reap_scratch_processes(roots: list[Path]) -> list[int]:
    """Kill every process living in or launched from this probe's scratch.

    A Machine Agent leaves a parked Console provider (Claude's ``--resume`` worker) running for the next agent to adopt,
    so stopping the passes is not enough; ``make prove`` reaps by its run marker, a standalone run needs this.
    """

    import signal

    needles = [str(root) for root in roots]
    killed = []
    for entry in Path("/proc").iterdir():
        if not entry.name.isdigit() or int(entry.name) == os.getpid():
            continue
        with contextlib.suppress(OSError):
            cwd = os.readlink(entry / "cwd")
            environ = (entry / "environ").read_bytes()
            if any(cwd.startswith(n) or f"={n}".encode() in environ for n in needles):
                os.kill(int(entry.name), signal.SIGKILL)
                killed.append(int(entry.name))
    return killed


def run(provider: str, engine: Path, cli: Path | None, out: Path, same_cwd: bool) -> dict[str, Any]:
    nonce = secrets.token_hex(4)
    markers = {step: f"CACHEQA_{step}_{nonce}" for step in STEPS}
    # Newest marker first: a provider that resends history carries every earlier marker too. Antigravity's latest user
    # text is not the typed message, so it matches anywhere in user text (as Terminal Truth does).
    scope = "any_user" if provider == "antigravity" else "latest"
    turns = [
        {"id": f"cq:{step}", "match": marker, "match_scope": scope, "reply": f"ok {step}"} for step, marker in reversed(markers.items())
    ]
    spec = CellSpec(provider, "console", "long_reply")
    plan = CellPlan(spec, nonce, Pacing(rate=200.0, tokens=4), turns=turns)
    root = Path(os.environ.get("TT_SCRATCH_ROOT") or "/dev/shm") / f"cq-{nonce}"
    root.mkdir(parents=True)
    dumps = {"A": out / provider / "A", "B": out / provider / "B"}
    for d in dumps.values():
        d.mkdir(parents=True, exist_ok=True)
    host = ScratchRuntimeHost(root)
    passes: dict[str, Any] = {}
    result: dict[str, Any] = {"provider": provider, "same_cwd": same_cwd, "markers": markers}
    saved = {k: os.environ.get(k) for k in ("TT_RUNTIME_HOST", "TT_RUNTIME_HOST_LOG", "TT_DUMP_REQUESTS_DIR")}
    try:
        host.start()
        os.environ["TT_RUNTIME_HOST"], os.environ["TT_RUNTIME_HOST_LOG"] = host.url, str(host.log_path)
        for name in ("A", "B"):
            os.environ["TT_DUMP_REQUESTS_DIR"] = str(dumps[name])
            passes[name] = build_pass(
                [spec], {spec.key: plan}, engine=engine, cli=cli, log=lambda m: print(f"[{provider}] {m}", flush=True)
            )
        api = RuntimeApi(host.url, host.token)
        a, b = passes["A"], passes["B"]
        machine_a, machine_b = a.shipper.machine_name, b.shipper.machine_name
        workspace_a = a.root / "w" / provider / f"console-{nonce}"
        workspace_a.mkdir(parents=True, exist_ok=True)
        workspace_b = workspace_a if same_cwd else b.root / "w" / provider / f"console-{nonce}"
        workspace_b.mkdir(parents=True, exist_ok=True)
        sid = str(_create_console_session(api, provider, machine_a, workspace_a)["session_id"])
        result.update(session_a=sid, machine_a=machine_a, machine_b=machine_b, cwd_a=str(workspace_a), cwd_b=str(workspace_b))
        requests: dict[str, dict[str, Any]] = {}
        for step in ("A1", "A2"):
            text = f"{markers[step]} reply with ok"
            sent = _turn(api, sid, text)
            requests[step] = _wait_request(dumps["A"], markers[step])
            result[f"{step}_state"] = _wait_terminal(api, sid, text, sent["client_request_id"])
        time.sleep(3)  # let machine A ship the last turn's transcript; the move restores from the archive
        status, body = api.post_raw(
            f"/api/sessions/{sid}/continuations",
            {
                "target_device_id": machine_b,
                "target_cwd": str(workspace_b),
                "message": f"{markers['B1']} reply with ok",
                "client_request_id": f"cq-move-{nonce}",
                "launch_surface": "test",
            },
            browser=True,
        )
        if status >= 300:
            raise RuntimeError(f"continuation refused: HTTP {status} {body[:600]}")
        moved = json.loads(body)
        result["continuation"] = {k: moved.get(k) for k in ("session_id", "mechanism", "state", "target_cwd")}
        child = str(moved["session_id"])
        requests["B1"] = _wait_request(dumps["B"], markers["B1"])
        _wait_session_idle(api, child)
        time.sleep(2)
        text = f"{markers['B2']} reply with ok"
        sent = _turn(api, child, text)
        requests["B2"] = _wait_request(dumps["B"], markers["B2"])
        result["B2_state"] = _wait_terminal(api, child, text, sent["client_request_id"])
        result["comparisons"] = comparisons = {
            "A1->A2 (same machine)": compare(requests["A1"], requests["A2"]),
            "A2->B1 (the move)": compare(requests["A2"], requests["B1"]),
            "B1->B2 (new machine)": compare(requests["B1"], requests["B2"]),
        }
        result["verdict"], result["detail"] = judge(provider, comparisons, same_cwd)
        return result
    except Exception as exc:  # noqa: BLE001
        result["error"] = f"{type(exc).__name__}: {exc}"
        return result
    finally:
        for pas in passes.values():
            with contextlib.suppress(Exception):
                stop_pass(pas, False)
        host.stop()
        result["reaped_pids"] = reap_scratch_processes([root, *(pas.root for pas in passes.values())])
        for key, value in saved.items():
            if value is None:
                os.environ.pop(key, None)
            else:
                os.environ[key] = value
        shutil.rmtree(root, ignore_errors=True)
        (out / provider / "result.json").write_text(json.dumps(result, indent=1))


def judge(provider: str, comparisons: dict[str, dict[str, Any]], same_cwd: bool) -> tuple[str, str]:
    """PASS when every turn on one machine repeats the previous request and the move does what the table says."""

    for label in ("A1->A2 (same machine)", "B1->B2 (new machine)"):
        c = comparisons[label]
        if not c["whole_prefix_kept"]:
            return "FAIL", f"{label} changed the prompt at {c['first_change']}: every turn would miss the cache"
    move = comparisons["A2->B1 (the move)"]
    key = move.get("prompt_cache_key")
    kept = move["whole_prefix_kept"] and (key is None or key["before"] == key["after"])
    expected, why = MOVE_KEEPS_PREFIX.get(provider, (False, "no recorded expectation"))
    if not same_cwd and provider in ("opencode", "pi"):
        expected = False
    summary = f"move kept {move['chars_kept']}/{move['chars_before']} chars" + (
        "" if move["whole_prefix_kept"] else f", first change at {move['first_change']}"
    )
    if key is not None and key["before"] != key["after"]:
        summary += ", prompt_cache_key changed"
    if kept != expected:
        return (
            "FAIL",
            f"{summary}; expected the move to {'keep' if expected else 'lose'} the prefix ({why}): update MOVE_KEEPS_PREFIX or fix it",
        )
    return "PASS", f"{summary} ({'kept' if kept else 'known miss'}: {why})"


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--provider", action="append", required=True)
    parser.add_argument("--engine", type=Path, required=True)
    parser.add_argument("--longhouse-cli", type=Path)
    parser.add_argument("--out", type=Path, required=True)
    parser.add_argument("--same-cwd", action="store_true")
    args = parser.parse_args(argv)
    failed = False
    for provider in args.provider:
        result = run(provider, args.engine, args.longhouse_cli, args.out, args.same_cwd)
        if "error" in result:
            failed = True
            print(f"{provider}: ERROR {result['error']}", flush=True)
            continue
        failed |= result["verdict"] != "PASS"
        print(f"{provider}: {result['verdict']} {result['detail']} (mechanism={result['continuation'].get('mechanism')})", flush=True)
        for label, c in result["comparisons"].items():
            line = f"  {label}: kept {c['chars_kept']}/{c['chars_before']} chars ({c['units_kept']}/{c['units_before']} units)"
            if not c["whole_prefix_kept"]:
                line += f", first change at {c['first_change']}"
            if "prompt_cache_key" in c:
                line += f", prompt_cache_key {'same' if c['prompt_cache_key']['before'] == c['prompt_cache_key']['after'] else 'CHANGED'}"
            print(line, flush=True)
    return 1 if failed else 0


if __name__ == "__main__":
    sys.exit(main())
