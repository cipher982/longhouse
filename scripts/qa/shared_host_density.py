#!/usr/bin/env python3
"""Measure one Linux shared runtime with empty synthetic tenant databases.

    python3 scripts/qa/shared_host_density.py --runtime ./longhouse-server

Allow at least 4096 open files for 50 databases (systemd LimitNOFILE).
SQLite connections and WALs can exhaust the usual 1024 soft limit.
Run by hand on a disposable bench host. Each JSON line is a measurement.
Only the final pass row means eviction, reopen and auth isolation succeeded.
Memory and IO describe the runtime process. This measures warm empty timeline
reads over fresh loopback connections, excluding ingress, imports and models.
"""

from __future__ import annotations

import argparse
import http.client
import json
import math
import os
import secrets
import signal
import subprocess
import tempfile
import time
from concurrent.futures import ThreadPoolExecutor
from pathlib import Path

TIMELINE = "/api/timeline/sessions"


def emit(phase, **values):
    print(json.dumps({"phase": phase, **values}), flush=True)


def create_tenants(root, count, idle):
    tenants = []
    for i in range(count):
        name = f"bench{i:03d}"
        (root / name).mkdir(mode=0o700)
        tenants.append(
            {
                "host": f"{name}.example.invalid",
                "subdomain": name,
                "instance_id": name,
                "owner_email": f"{name}@example.invalid",
                "jwt_secret": secrets.token_urlsafe(32),
                "internal_api_secret": secrets.token_urlsafe(32),
                "ai_titles_enabled": False,
            }
        )
    path = root / "manifest.json"
    with os.fdopen(
        os.open(path, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600), "w"
    ) as f:
        json.dump({"idle_seconds": idle, "tenants": tenants}, f)
    return tenants


def descriptors(proc):
    links = []
    for fd in (proc / "fd").iterdir():
        try:
            links.append(os.readlink(fd))
        except FileNotFoundError:
            pass  # Descriptor closed between readdir and readlink.
    return links


def listener(proc):
    # Port 0 avoids reserving and releasing a port. Linux net/tcp lists the
    # entire namespace, so match the child's socket inode before sending data.
    links = descriptors(proc)
    for line in (proc / "net/tcp").read_text().splitlines()[1:]:
        fields = line.split()
        if fields[3] == "0A" and f"socket:[{fields[9]}]" in links:
            ip, port = fields[1].split(":")
            if ip != "0100007F":
                raise RuntimeError("runtime listener is not loopback-only")
            return int(port, 16)
    return None


def wait_until(child, condition, timeout, description):
    end = time.monotonic() + timeout
    while child.poll() is None:
        result = condition()
        if result:
            return result
        if time.monotonic() >= end:
            raise TimeoutError(description)
        time.sleep(0.2)
    raise RuntimeError(
        f"runtime exited with status {child.returncode} during {description}"
    )


def request(port, tenant, path, token=None, expected=200):
    headers = {"Host": tenant["host"]}
    body = None
    if token is None:
        headers["X-Internal-Token"] = tenant["internal_api_secret"]
        headers["Content-Type"] = "application/json"
        body = b'{"kind":"web"}'
    else:
        headers["Authorization"] = f"Bearer {token}"
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=30)
    start = time.perf_counter()
    try:
        conn.request("POST" if body else "GET", path, body, headers)
        response = conn.getresponse()
        data = response.read()
        ms = (time.perf_counter() - start) * 1000
        if response.status != expected:
            raise RuntimeError(
                f"{tenant['host']} {path} expected {expected}, got {response.status}"
            )
        return (json.loads(data) if expected == 200 else None), ms
    finally:
        conn.close()


def check_identity(port, tenant):
    user, ms = request(port, tenant, "/api/auth/status", tenant["token"])
    if user["user"]["email"] != tenant["owner_email"]:
        raise RuntimeError("unexpected owner identity")
    return ms


def timeline(port, tenant):
    page, ms = request(port, tenant, TIMELINE, tenant["token"])
    if page["sessions"] != []:
        raise RuntimeError("expected an empty synthetic timeline")
    return ms


def distribution(values):
    ordered = sorted(values)
    return {
        "n": len(values),
        **{
            f"p{p}": round(ordered[math.ceil(len(values) * p / 100) - 1], 3)
            for p in (50, 95, 100)
        },
    }


def counters(proc, file):
    return {
        key.rstrip(":"): int(value[0])
        for key, *value in map(str.split, (proc / file).read_text().splitlines())
        if value and value[0].isdigit()
    }


def idle_usage(proc):
    stats = (proc / "stat").read_text().rsplit(")", 1)[1].split()
    io = counters(proc, "io")
    return (
        time.monotonic(),
        (int(stats[11]) + int(stats[12])) / os.sysconf("SC_CLK_TCK"),
        io,
    )


def catalogs(links):
    return {path for path in links if path.endswith("/longhouse-live.db")}


def measure(proc, root, active, seconds):
    start, cpu, io = idle_usage(proc)
    time.sleep(seconds)
    end, cpu_end, io_end = idle_usage(proc)
    links = descriptors(proc)
    expected = {str(root / t["subdomain"] / "longhouse-live.db") for t in active}
    if catalogs(links) != expected:
        raise RuntimeError("unexpected open catalogs during sample, check idle timeout")
    memory = counters(proc, "smaps_rollup")
    status = counters(proc, "status")
    return {
        "open_catalogs": len(expected),
        "rss_kib": memory["Rss"],
        "pss_kib": memory["Pss"],
        "peak_rss_kib": status["VmHWM"],
        "threads": status["Threads"],
        "fds": len(links),
        "idle_cores": round((cpu_end - cpu) / (end - start), 4),
        "idle_seconds": round(end - start, 3),
        **{
            f"idle_{key}": io_end[key] - io[key]
            for key in ("read_bytes", "write_bytes")
        },
    }


def run(child, root, tenants, args):
    proc = Path("/proc") / str(child.pid)
    port = wait_until(child, lambda: listener(proc), 30, "listener startup")
    emit("baseline", **measure(proc, root, [], args.settle_seconds))
    opened = 0
    for count in args.counts:
        active = tenants[:count]
        cold = []
        for tenant in active[opened:]:
            result, ms = request(port, tenant, "/api/internal/auth/sessions")
            tenant["token"] = result["token"]
            cold.append(ms)
            check_identity(port, tenant)
            timeline(port, tenant)
        opened = count
        workers = min(8, count)
        with ThreadPoolExecutor(max_workers=workers) as pool:
            warm = list(pool.map(lambda t: timeline(port, t), active * args.rounds))
        emit(
            "warm",
            workers=workers,
            cold_login_ms=distribution(cold),
            timeline_ms=distribution(warm),
            **measure(proc, root, active, args.settle_seconds),
        )

    for i, tenant in enumerate(tenants):
        request(port, tenant, TIMELINE, tenants[i - 1]["token"], expected=401)
    start = time.monotonic()
    wait_until(
        child,
        lambda: not catalogs(descriptors(proc)),
        2 * args.idle_seconds + 15,
        "catalog eviction",
    )
    emit(
        "evicted",
        wait_seconds=round(time.monotonic() - start, 3),
        **measure(proc, root, [], args.settle_seconds),
    )
    ms = check_identity(port, tenants[0])
    timeline(port, tenants[0])
    emit(
        "reopened",
        auth_status_ms=round(ms, 3),
        **measure(proc, root, tenants[:1], args.settle_seconds),
    )


def benchmark(args):
    with tempfile.TemporaryDirectory(
        prefix="shared-density-", dir=args.scratch_parent
    ) as scratch:
        root = Path(scratch).resolve()
        tenants = create_tenants(root, args.counts[-1], args.idle_seconds)
        command = [
            str(args.runtime.resolve(strict=True)),
            "serve",
            "--bind",
            "127.0.0.1:0",
            "--data-dir",
            str(root),
            "--tenant-manifest",
            str(root / "manifest.json"),
            "--control-plane-url",
            "https://127.0.0.1:1",
        ]
        env = {
            "HOME": scratch,
            "TMPDIR": scratch,
            "PATH": os.defpath,
            "RUST_LOG": "warn",
        }
        child = subprocess.Popen(
            command,
            cwd=root,
            env=env,
            stdin=subprocess.DEVNULL,
            stdout=subprocess.DEVNULL,
            start_new_session=True,
        )
        try:
            run(child, root, tenants, args)
        finally:
            if child.poll() is None:
                child.terminate()
                try:
                    child.wait(timeout=15)
                except subprocess.TimeoutExpired:
                    child.kill()
                    child.wait()
        if child.returncode:
            raise RuntimeError(f"runtime stopped with {child.returncode}")
    emit("pass", cross_host_rejections=len(tenants))


def interrupted(*_):
    raise SystemExit(128 + signal.SIGTERM)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--runtime", type=Path, required=True)
    parser.add_argument("--scratch-parent", type=Path)
    parser.add_argument(
        "--counts", type=lambda s: [int(n) for n in s.split(",")], default="1,5,10,50"
    )
    parser.add_argument("--idle-seconds", type=int, default=15)
    parser.add_argument("--settle-seconds", type=int, default=2)
    parser.add_argument("--rounds", type=int, default=5)
    args = parser.parse_args()
    if (
        args.counts != sorted(set(args.counts))
        or args.counts[0] < 1
        or not 2 <= args.counts[-1] <= 100
    ):
        parser.error(
            "use increasing positive tenant counts ending at 2–100 to test isolation"
        )
    if not 1 <= args.settle_seconds < args.idle_seconds or not 1 <= args.rounds <= 100:
        parser.error("require 1 <= settle-seconds < idle-seconds and 1–100 rounds")
    signal.signal(signal.SIGTERM, interrupted)
    benchmark(args)


if __name__ == "__main__":
    main()
