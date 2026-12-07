#!/usr/bin/env python3
"""Prove the import budget on a disposable Runtime Host with a history bigger than it.

Builds a synthetic Claude history under a scratch HOME (text from this repo,
screenshots from `.playwright-mcp/`, ages spread over a year, every session older
than a day so all of it is imported history), connects a Machine Agent to the
host with an `all history` scope, and reports:

- which sessions arrived, and in what order (newest first);
- that the import stopped (`limit_reached` in the host's import status) with
  older sessions left on the machine;
- that a session written after the budget was spent still ships;
- the stored bytes the host reports, against the source bytes and the image
  bytes in the fixture, when `--ssh-target` and `--tenant` allow reading
  `/metrics`.

Never run against a user's tenant or the dogfood tenant. The scratch tree and the
engine are removed in `finally`.

Run by hand: it needs a disposable Runtime Host, a host token and a built engine,
and it fills that host past its import budget, which no CI lane provides.

  python3 scripts/qa/import_budget_proof.py --remote-url https://<tenant>.longhouse.ai \
    --token-file /path/to/token --engine-bin /path/to/longhouse-engine \
    [--ssh-target cube --tenant release-canary-a]
"""

from __future__ import annotations

import argparse
import base64
import importlib.util
import json
import os
import random
import shutil
import subprocess
import sys
import tempfile
import time
import uuid
from datetime import UTC
from datetime import datetime
from datetime import timedelta
from pathlib import Path
from typing import Any

ROOT = Path(__file__).resolve().parents[2]
spec = importlib.util.spec_from_file_location("import_bench", ROOT / "scripts/qa/import_bench.py")
bench = importlib.util.module_from_spec(spec)
assert spec and spec.loader
spec.loader.exec_module(bench)

PROJECT_DIR = "-tmp-import-budget-proof"
DAY = 86400


def text_pool() -> list[str]:
    chunks: list[str] = []
    for path in sorted((ROOT / "server/zerg").rglob("*.py"))[:400]:
        lines = path.read_text(encoding="utf-8", errors="replace").splitlines()
        for start in range(0, len(lines), 40):
            chunk = "\n".join(lines[start : start + 40])
            if len(chunk) > 400:
                chunks.append(chunk)
    return chunks


def unique_png(png: bytes, rng: random.Random) -> bytes:
    """The same screenshot with one pixel changed, so the host (which stores media once per content hash) counts it again."""
    from io import BytesIO

    from PIL import Image

    image = Image.open(BytesIO(png)).convert("RGB")
    image.putpixel((0, 0), (rng.randrange(256), rng.randrange(256), rng.randrange(256)))
    out = BytesIO()
    image.save(out, format="PNG", compress_level=6)
    return out.getvalue()


def image_pool(image_dir: Path) -> list[bytes]:
    images = [p.read_bytes() for p in sorted(image_dir.glob("*.png")) if 150 * 1024 < p.stat().st_size < 900 * 1024]
    if not images:
        raise SystemExit("no screenshots of at least 150 KB under .playwright-mcp/")
    return images


def record(kind: str, session: str, parent: str | None, stamp: datetime, message: dict[str, Any]) -> tuple[str, str]:
    uid = str(uuid.uuid4())
    line = {
        "parentUuid": parent,
        "isSidechain": False,
        "type": kind,
        "userType": "external",
        "message": message,
        "uuid": uid,
        "timestamp": stamp.isoformat().replace("+00:00", "Z"),
        "cwd": "/tmp/import-budget-proof",
        "sessionId": session,
        "version": "2.1.283",
        "entrypoint": "cli",
    }
    # Compact JSON like the real transcripts: the image scanner looks for `"media_type":"image/`.
    return uid, json.dumps(line, separators=(",", ":")) + "\n"


def build_fixture(home: Path, sessions: int, texts: list[str], images: list[bytes], rng: random.Random) -> list[dict[str, Any]]:
    project = home / ".claude" / "projects" / PROJECT_DIR
    project.mkdir(parents=True, mode=0o700)
    now = datetime.now(UTC)
    manifest: list[dict[str, Any]] = []
    for rank in range(sessions):
        age_days = 2 + rank * (360 / sessions)  # rank 0 is the newest
        started = now - timedelta(days=age_days)
        session = str(uuid.uuid4())
        lines: list[str] = []
        parent: str | None = None
        image_bytes = 0
        with_images = rank % 2 == 0
        for turn in range(rng.randint(6, 12)):
            stamp = started + timedelta(seconds=turn * 20)
            content: Any = f"fixture rank={rank} age_days={age_days:.1f} turn={turn}\n{rng.choice(texts)}"
            if with_images and turn == 1:
                blocks: list[dict[str, Any]] = [{"type": "text", "text": content}]
                for _ in range(rng.randint(1, 2)):
                    png = unique_png(rng.choice(images), rng)
                    image_bytes += len(png)
                    blocks.append(
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": base64.b64encode(png).decode()}}
                    )
                content = blocks
            parent, line = record("user", session, parent, stamp, {"role": "user", "content": content})
            lines.append(line)
            parent, line = record(
                "assistant",
                session,
                parent,
                stamp + timedelta(seconds=8),
                {"role": "assistant", "content": [{"type": "text", "text": rng.choice(texts)}], "model": "claude-fixture"},
            )
            lines.append(line)
        path = project / f"{session}.jsonl"
        path.write_text("".join(lines), encoding="utf-8")
        mtime = (started + timedelta(minutes=5)).timestamp()
        os.utime(path, (mtime, mtime))
        manifest.append(
            {
                "rank": rank,
                "session": session,
                "age_days": round(age_days, 1),
                "source_bytes": path.stat().st_size,
                "image_bytes": image_bytes,
                "path": str(path),
            }
        )
    return manifest


def stored_bytes(ssh_target: str | None, tenant: str | None) -> dict[str, float] | None:
    if not ssh_target or not tenant:
        return None
    cmd = [
        "ssh",
        ssh_target,
        f"docker exec longhouse-{tenant} sh -c 'du -sb /data/objects-v2/raw /data/objects-v2/render /data/longhouse-live.db /data/longhouse-live.db-wal'",
    ]
    try:
        out = subprocess.run(cmd, check=True, text=True, capture_output=True, timeout=60).stdout
    except Exception:
        return None
    found = {Path(path).name: float(size) for size, path in (line.split(None, 1) for line in out.strip().splitlines())}
    query = (
        "import sqlite3;c=sqlite3.connect('file:/data/longhouse-live.db?mode=ro',uri=True);"
        "print(*c.execute('select count(*),coalesce(sum(byte_size),0),coalesce(max(byte_size),0) from media_objects').fetchone())"
    )
    try:
        count, total, largest = subprocess.run(
            ["ssh", ssh_target, f'docker exec longhouse-{tenant} python3 -c "{query}"'],
            check=True,
            text=True,
            capture_output=True,
            timeout=60,
        ).stdout.split()
        found.update({"media_objects": float(count), "media_bytes": float(total), "media_largest_bytes": float(largest)})
    except Exception:
        pass
    return found or None


def import_state(base_url: str, token: str, device_id: str) -> dict[str, Any]:
    status, body, _ = bench.http("GET", f"{base_url}/api/agents/machines/import-status", token=token, timeout=30)
    machines = body.get("machines", []) if status == 200 else []
    for machine in machines:
        if device_id in (machine.get("device_id"), machine.get("machine_name")):
            return machine
    return {"state": f"no status for {device_id} (http {status})"}


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("--remote-url", required=True)
    parser.add_argument("--token-file", type=Path, required=True)
    parser.add_argument("--engine-bin", type=Path, required=True)
    parser.add_argument("--sessions", type=int, default=90)
    parser.add_argument("--image-dir", type=Path, default=ROOT / ".playwright-mcp", help="PNG screenshots of at least 150 KB")
    parser.add_argument("--settle-seconds", type=int, default=120, help="no new session for this long means the import has stopped")
    parser.add_argument("--timeout-seconds", type=int, default=1800)
    parser.add_argument("--device-id", default="import-budget-proof", help="the device id the token was minted for")
    parser.add_argument("--ssh-target")
    parser.add_argument("--tenant")
    args = parser.parse_args()
    base_url = args.remote_url.rstrip("/")
    token = args.token_file.read_text(encoding="utf-8").strip()
    rng = random.Random(20261207)
    scratch = Path(tempfile.mkdtemp(prefix="ibp-", dir="/tmp"))
    engine: subprocess.Popen[Any] | None = None
    result: dict[str, Any] = {"remote_url": base_url, "status": "fail"}
    try:
        home = scratch / "home"
        home.mkdir()
        manifest = build_fixture(home, args.sessions, text_pool(), image_pool(args.image_dir), rng)
        by_session = {m["session"].lower(): m for m in manifest}
        result["fixture"] = {
            "sessions": len(manifest),
            "source_bytes": sum(m["source_bytes"] for m in manifest),
            "image_bytes": sum(m["image_bytes"] for m in manifest),
            "sessions_with_images": sum(1 for m in manifest if m["image_bytes"]),
        }
        longhouse_home = home / ".longhouse"
        (longhouse_home / "machine").mkdir(parents=True, mode=0o700)
        (longhouse_home / "machine" / "import-scope.json").write_text(
            json.dumps(
                {"schema_version": 1, "since": None, "projects": [], "chosen_at": datetime.now(UTC).isoformat(), "chosen_via": "cli"}
            )
        )
        result["stored_before"] = stored_bytes(args.ssh_target, args.tenant)
        # No provider CLI on PATH, ever.
        env = {
            "PATH": "/usr/bin:/bin",
            "HOME": str(home),
            "LONGHOUSE_HOME": str(longhouse_home),
            "XDG_CONFIG_HOME": str(home / ".config"),
            "XDG_DATA_HOME": str(home / ".local/share"),
            "CLAUDE_CONFIG_DIR": str(home / ".claude"),
            "RUST_LOG": "info",
        }
        log_dir = scratch / "engine-logs"
        log = (scratch / "engine.log").open("w")
        engine = subprocess.Popen(
            [
                str(args.engine_bin),
                "connect",
                "--url",
                base_url,
                "--token",
                token,
                "--db",
                str(scratch / "engine.db"),
                "--compression",
                "zstd",
                "--log-dir",
                str(log_dir),
                "--machine-name",
                args.device_id,
            ],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        try:
            bench.wait_for_engine_watching(log_dir, engine)
        except RuntimeError as error:
            raise RuntimeError(f"{error}: {(scratch / 'engine.log').read_text(errors='replace')[-1500:]}") from error
        started = time.monotonic()
        arrival: dict[str, float] = {}
        last_change = started
        states: list[tuple[float, str]] = []
        while time.monotonic() - started < args.timeout_seconds:
            if engine.poll() is not None:
                tail = (scratch / "engine.log").read_text(errors="replace")[-1500:]
                raise RuntimeError(f"Machine Agent exited ({engine.returncode}): {tail}")
            visible = {sid for sid in bench.visible_sessions(base_url, token, {200: 0}) if sid in by_session}
            for sid in visible - arrival.keys():
                arrival[sid] = round(time.monotonic() - started, 1)
                last_change = time.monotonic()
            state = import_state(base_url, token, args.device_id).get("state", "?")
            if not states or states[-1][1] != state:
                states.append((round(time.monotonic() - started, 1), state))
            if time.monotonic() - last_change > args.settle_seconds and arrival:
                break
            time.sleep(3)
        imported = sorted((by_session[s]["rank"] for s in arrival))
        order = sorted(arrival, key=lambda s: (arrival[s], by_session[s]["rank"]))
        newest_first = [by_session[s]["rank"] for s in order]
        k = len(imported)
        result["import"] = {
            "imported_sessions": k,
            "left_on_machine": len(manifest) - k,
            "imported_ranks_are_the_newest": imported == list(range(k)),
            "gaps_below_cutoff": sorted(set(range(k)) - set(imported)),
            "oldest_imported_age_days": by_session[order[-1]]["age_days"] if order else None,
            "newest_skipped_age_days": manifest[k]["age_days"] if k < len(manifest) else None,
            "arrival_order_ranks_first_20": newest_first[:20],
            "imported_source_bytes": sum(m["source_bytes"] for m in manifest if m["rank"] in imported),
            "import_status_states": states,
            "final_import_status": import_state(base_url, token, args.device_id),
        }
        result["stored_after_import"] = stored_bytes(args.ssh_target, args.tenant)
        live = bench.LiveProbe(home, base_url, token)
        live.start()
        time.sleep(30)
        live.stop.set()
        live.join(timeout=70)
        result["live_session_after_budget_spent"] = live.summary()
        result["stored_after_live"] = stored_bytes(args.ssh_target, args.tenant)
        live_ok = bool(live.latencies) and live.timeouts == 0
        result["status"] = "pass" if (k > 0 and k < len(manifest) and live_ok) else "fail"
    finally:
        if engine is not None:
            bench.stop_process(engine)
        shutil.rmtree(scratch, ignore_errors=True)
    print(json.dumps(result, indent=2))
    return 0 if result["status"] == "pass" else 1


if __name__ == "__main__":
    sys.exit(main())
