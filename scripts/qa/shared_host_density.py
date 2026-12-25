#!/usr/bin/env python3
"""Load one shared Longhouse runtime with synthetic history and see what breaks.

    python3 scripts/qa/shared_host_density.py --image REPO@sha256:DIGEST \
        --engine ./longhouse-engine-linux-x64 --corpus DIR --scratch DIR [--workers 2]

Run it on a disposable Linux Docker host. It starts one runtime container
(8 CPUs, 30 GB by default) serving up to 16 tenants, and one container of
Machine Agents that import each tenant's history from DIR/t00 ... DIR/t15.
Each of those is a fake HOME holding .claude/projects (and .codex/sessions);
generate them with control-plane/scripts/ops/stranger_corpus.py, never from
real transcripts. Make t00 about 2 GB and the rest 100 to 300 MB; each tenant
needs its own seed so session ids differ. --scratch needs room for a second
copy of the corpus. Every phase prints one JSON line:

  import5, import10   t00-t04, then t05-t09 import: memory, open files, quiet reads
  idle                reads from t00-t04 and a live append on t01, nothing importing
  storm               t10-t12 import for the first time while the same reads run;
                      t13 joins and t09 leaves by rewriting the manifest
  attack              every tenant's tokens against every other tenant's host
  kill                kill -9 while t13-t15 import, restart, compare counts

Latencies come from one client thread per tenant with a pause between requests,
so they describe a user, not saturation. Exit status is 1 if any isolation,
manifest or count check failed.

Run by hand: it needs a disposable Docker host with 30 GB to give the runtime, a
published image, an engine build and several GB of generated corpus, and its
latencies only mean something when nothing else is loading that host.
"""

import argparse
import base64
import http.client
import json
import math
import os
import random
import re
import secrets
import shutil
import subprocess
import tempfile
import threading
import time
import uuid
from pathlib import Path

NAMES = [f"t{i:02d}" for i in range(16)]
QUIET = NAMES[:5]
HOST = "{}.bench.local"  # the engine allows plain http only to .local, .ts.net and loopback
SERVER, ENGINES, NET = "shload-server", "shload-engines", "shload-net"
TIMELINE = "/api/timeline/sessions"
FAILURES = []


def emit(phase, **values):
    print(json.dumps({"phase": phase, **values}), flush=True)


def check(ok, what):
    if not ok:
        FAILURES.append(what)
    return ok


def docker(*args, check=True):
    done = subprocess.run(["docker", *args], capture_output=True, text=True)
    if check and done.returncode:
        raise RuntimeError(f"docker {args[0]}: {done.stderr.strip()}")
    return done.stdout.strip()


def dist(values):
    v = sorted(values)
    if not v:
        return {"n": 0}
    pick = lambda p: round(v[math.ceil(len(v) * p / 100) - 1], 1)
    return {"n": len(v), "p50": pick(50), "p95": pick(95), "max": round(v[-1], 1)}


def call(port, host, path, token=None, method="GET", body=None, headers=(), agents=None):
    """One request on a fresh connection. `headers` may repeat a name (two Host lines)."""
    conn = http.client.HTTPConnection("127.0.0.1", port, timeout=60)
    start = time.perf_counter()
    try:
        conn.putrequest(method, path, skip_host=True, skip_accept_encoding=True)
        for pair in [("Host", host), *headers]:
            conn.putheader(*pair)
        if token:
            conn.putheader("Authorization", f"Bearer {token}")
        if agents:
            conn.putheader("X-Agents-Token", agents)
        data = json.dumps(body).encode() if body is not None else None
        if data is not None:
            conn.putheader("Content-Type", "application/json")
            conn.putheader("Content-Length", str(len(data)))
        conn.endheaders(data)
        response = conn.getresponse()
        payload = response.read()
        return response.status, payload.decode(errors="replace"), (time.perf_counter() - start) * 1000
    except OSError:
        return 0, "", (time.perf_counter() - start) * 1000
    finally:
        conn.close()


def parse(text):
    try:
        return json.loads(text)
    except ValueError:
        return {}


class Tenant:
    def __init__(self, name, corpus, root):
        self.name, self.host = name, HOST.format(name)
        self.corpus, self.home = corpus / name, root / "home" / name
        self.jwt_secret, self.internal = secrets.token_urlsafe(32), secrets.token_urlsafe(32)
        self.email = f"{name}@example.invalid"
        self.device = str(uuid.uuid4())
        self.token = self.agents = None
        self.files = self.bytes = 0
        self.samples = []  # (session id, a word only that session has)
        self.live_sessions = 0  # sessions the live append added

    def entry(self):
        return {"host": self.host, "subdomain": self.name, "instance_id": self.name, "owner_email": self.email,
                "jwt_secret": self.jwt_secret, "internal_api_secret": self.internal, "ai_titles_enabled": False}

    def prepare(self):
        """Copy the history in (the engine writes beside it) and pick sessions to read."""
        if self.files:
            return
        shutil.copytree(self.corpus, self.home, symlinks=True)
        paths = list(self.home.rglob("*.jsonl"))
        self.files, self.bytes = len(paths), sum(p.stat().st_size for p in paths)
        claude = [p for p in paths if ".claude" in p.parts]
        for p in random.Random(self.name).sample(claude, min(30, len(claude))):
            words = re.search(r"\((\w+ \w+ \w+)\)", p.open().readline())
            if words:
                self.samples.append((p.stem, words.group(1).split()[0]))


class Run:
    def __init__(self, args):
        self.a = args
        self.root = Path(tempfile.mkdtemp(prefix="shload-", dir=args.scratch))
        for d in ("data", "cfg", "home"):
            (self.root / d).mkdir(mode=0o700)
        self.t = {n: Tenant(n, args.corpus, self.root) for n in NAMES}
        self.listed, self.samples = [], []
        self.port = 20000 + os.getpid() % 20000
        self.sampling = threading.Event()

    def publish(self, names):
        """Serve exactly these tenants: write a new manifest and rename it over the old one."""
        for n in names:
            (self.root / "data" / n).mkdir(mode=0o700, exist_ok=True)
        self.listed = list(names)
        tmp = self.root / "cfg" / "manifest.new"
        with os.fdopen(os.open(tmp, os.O_CREAT | os.O_WRONLY | os.O_TRUNC, 0o600), "w") as f:
            json.dump({"idle_seconds": 600, "tenants": [self.t[n].entry() for n in names]}, f)
        os.replace(tmp, self.root / "cfg" / "manifest")

    def start_server(self, first=True):
        if not first:
            docker("start", SERVER)
        else:
            aliases = [x for n in NAMES for x in ("--network-alias", HOST.format(n))]
            docker("run", "-d", "--name", SERVER, "--network", NET, "--cpus", self.a.cpus, "--memory", self.a.memory,
                   "--memory-swap", self.a.memory, *aliases, "-p", f"127.0.0.1:{self.port}:8000",
                   "-v", f"{self.root / 'data'}:/data", "-v", f"{self.root / 'cfg'}:/cfg:ro",
                   "-e", "RUST_LOG=warn", "-e", f"LONGHOUSE_NORMALIZER_MAX_WORKERS={self.a.workers}",
                   self.a.image, "nice", "-n", "10", "longhouse-server", "serve", "--host", "0.0.0.0", "--port", "8000",
                   "--data-dir", "/data", "--tenant-manifest", "/cfg/manifest", "--control-plane-url", "https://127.0.0.1:1")
        for _ in range(120):
            if call(self.port, self.t[self.listed[0]].host, "/api/auth/status")[0] in (200, 401):
                return
            time.sleep(0.5)
        raise RuntimeError("server did not answer")

    def login(self, t):
        status, body, _ = call(self.port, t.host, "/api/internal/auth/sessions", method="POST", body={"kind": "web"},
                               headers=[("X-Internal-Token", t.internal)])
        check(status == 200, f"login {t.name}: {status}")
        t.token = parse(body).get("token")
        status, body, _ = call(self.port, t.host, "/api/devices/tokens", t.token, "POST", {"device_id": t.device, "name": t.name})
        check(status in (200, 201), f"device token {t.name}: {status}")
        t.agents = parse(body).get("token")

    def total(self, t):
        return parse(call(self.port, t.host, f"{TIMELINE}?days_back=3650&limit=1", t.token)[1]).get("total")

    def sample_loop(self):
        """Server numbers every 2 s from inside the container (PID 1 is the server)."""
        script = ('grep -E "^(VmRSS|Threads):" /proc/1/status; echo fds $(ls /proc/1/fd | wc -l); '
                  'echo parsers $(grep -l longhouse-norm /proc/[0-9]*/comm 2>/dev/null | wc -l); '
                  'grep -E "^usage_usec" /sys/fs/cgroup/cpu.stat; echo cgmem $(cat /sys/fs/cgroup/memory.current); '
                  'grep -E "^anon " /sys/fs/cgroup/memory.stat')
        while self.sampling.is_set():
            row = {"at": time.monotonic()}
            for line in docker("exec", SERVER, "sh", "-c", script, check=False).splitlines():
                key, *value = line.replace(":", " ").split()
                if value:
                    row[key] = int(value[0])
            if "VmRSS" in row and "anon" in row:
                self.samples.append(row)
            time.sleep(2)

    def measure(self, since):
        rows = [r for r in self.samples if r["at"] >= since]
        if not rows:
            return {}
        span = rows[-1]["at"] - rows[0]["at"]
        return {"rss_mib_end": round(rows[-1]["VmRSS"] / 1024), "rss_mib_max": round(max(r["VmRSS"] for r in rows) / 1024),
                "container_anon_mib_max": round(max(r["anon"] for r in rows) / 2**20),
                "container_total_mib_max": round(max(r["cgmem"] for r in rows) / 2**20),
                "fds_end": rows[-1]["fds"], "fds_max": max(r["fds"] for r in rows),
                "threads_max": max(r["Threads"] for r in rows), "parsers_max": max(r["parsers"] for r in rows),
                "cores_avg": round((rows[-1]["usage_usec"] - rows[0]["usage_usec"]) / 1e6 / span, 2) if span else None}

    def engine(self, t):
        t.prepare()
        if not t.token:
            self.login(t)
        h = f"/home/{t.name}"
        env = ["-e", "LONGHOUSE_ALLOW_INSECURE_HTTP=1", "-e", f"HOME={h}", "-e", f"LONGHOUSE_HOME={h}/.longhouse",
               "-e", f"CLAUDE_CONFIG_DIR={h}/.claude", "-e", "RUST_LOG=info"]
        docker("exec", "-d", *env, ENGINES, "nice", "-n", "10", "/engine", "connect", "--url", f"http://{t.host}:8000",
               "--token", t.agents, "--db", f"{h}/engine.db", "--compression", "zstd", "--log-dir", f"{h}/logs",
               "--machine-name", t.device)

    def progress(self, t):
        """(source bytes the server acknowledged, sources fully acknowledged) from the engine's status file."""
        try:
            p = json.loads((t.home / ".longhouse/agent/engine-status.json").read_text())["history_import"]["progress"]
            return int(p["acknowledged_source_bytes"]), sum(int(x.get("complete_source_count", 0)) for x in p["providers"])
        except (OSError, ValueError, KeyError, TypeError):
            return 0, 0

    def wait_imports(self, names, timeout=3600, stop=lambda: False):
        """Seconds until each tenant's engine reports every source acknowledged (None if not in time)."""
        start, done = time.monotonic(), {}
        while len(done) < len(names) and time.monotonic() - start < timeout and not stop():
            for n in names:
                if n not in done and self.progress(self.t[n])[1] >= self.t[n].files:
                    done[n] = round(time.monotonic() - start, 1)
            time.sleep(1)
        return {n: done.get(n) for n in names}

    def mismatches(self, names, wait=180):
        """Tenants whose session count is not what their engine sent: {name: (served, sent)}."""
        end = time.monotonic() + wait
        while True:
            bad = {}
            for n in names:
                served, sent = self.total(self.t[n]), self.t[n].files + self.t[n].live_sessions
                if served != sent:
                    bad[n] = (served, sent)
            if not bad or time.monotonic() > end:
                return bad
            time.sleep(3)


class Readers:
    """One user per quiet tenant: timeline, open a session, search, with a pause between."""

    def __init__(self, run, names=QUIET, pause=0.25):
        self.run, self.names, self.pause, self.rows, self.stop = run, names, pause, [], threading.Event()
        self.threads = [threading.Thread(target=self.loop, args=(run.t[n],), daemon=True) for n in names]

    def loop(self, t):
        rng, n = random.Random(t.name), 0
        while not self.stop.is_set():
            sid, word = rng.choice(t.samples)
            op = ("timeline", "detail", "search")[n % 3]
            path = {"timeline": TIMELINE, "detail": f"{TIMELINE}/{sid}/workspace", "search": f"{TIMELINE}?query={word}"}[op]
            status, _, ms = call(self.run.port, t.host, path, t.token)
            self.rows.append((op, t.name, status, ms))
            n += 1
            self.stop.wait(self.pause)

    def __enter__(self):
        for th in self.threads:
            th.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        for th in self.threads:
            th.join()

    def summary(self):
        ms = lambda op, name=None: [r[3] for r in self.rows if r[0] == op and r[2] == 200 and name in (None, r[1])]
        ops = ("timeline", "detail", "search")
        return {**{op: dist(ms(op)) for op in ops}, "t00_only": {op: dist(ms(op, self.names[0])) for op in ops},
                "throttled_429": sum(r[2] == 429 for r in self.rows), "failed": sum(r[2] not in (200, 429) for r in self.rows)}


class LiveAppend:
    """Append a line to a fresh transcript every 5 s; time append to readable on the host."""

    def __init__(self, run, t):
        self.run, self.t, self.stop, self.result = run, t, threading.Event(), {}
        self.thread = threading.Thread(target=self.loop, daemon=True)
        t.live_sessions += 1

    def loop(self):
        run, t, sid = self.run, self.t, str(uuid.uuid4())
        path = t.home / ".claude/projects/-tmp-live" / f"{sid}.jsonl"
        path.parent.mkdir(parents=True, exist_ok=True)
        latencies, missed, parent, n = [], 0, None, 0
        while not self.stop.is_set():
            marker, line_id = f"live-{n}-{secrets.token_hex(4)}", str(uuid.uuid4())
            line = {"parentUuid": parent, "isSidechain": False, "type": "user", "userType": "external", "uuid": line_id,
                    "message": {"role": "user", "content": marker}, "cwd": "/tmp/live", "sessionId": sid,
                    "version": "2.0.76", "timestamp": time.strftime("%Y-%m-%dT%H:%M:%S.000Z", time.gmtime())}
            parent, n, began = line_id, n + 1, time.monotonic()
            with path.open("a") as f:
                f.write(json.dumps(line) + "\n")
            while not self.stop.is_set():
                if marker in call(run.port, t.host, f"/api/agents/storage/v2/sessions/{sid}/events?anchor=tail&limit=20", agents=t.agents)[1]:
                    latencies.append((time.monotonic() - began) * 1000)
                    break
                if time.monotonic() - began > 30:
                    missed += 1
                    break
                time.sleep(0.2)
            self.stop.wait(max(0, 5 - (time.monotonic() - began)))
        self.result = {**dist(latencies), "missed": missed}

    def __enter__(self):
        self.thread.start()
        return self

    def __exit__(self, *_):
        self.stop.set()
        self.thread.join()


def phase_import(run, label, names, everyone):
    for n in names:
        run.t[n].prepare()
    began = time.monotonic()
    with Readers(run, QUIET if label == "import10" else []) as readers:
        for n in names:
            run.engine(run.t[n])
        seconds = run.wait_imports(names)
    during = run.measure(began)
    bad = run.mismatches(everyone)
    check(not bad and all(seconds.values()), f"{label}: imports incomplete or counts differ (served, sent): {bad}")
    for n in everyone:  # open every tenant so memory is read with all of them loaded
        call(run.port, run.t[n].host, TIMELINE, run.t[n].token)
    time.sleep(6)
    emit(label, tenants=len(everyone), imported_gb=round(sum(run.t[n].bytes for n in names) / 1e9, 2), import_seconds=seconds,
         reads_during_import=readers.summary() if readers.rows else None, during_import=during,
         at_rest=run.measure(time.monotonic() - 5), count_mismatch=bad)


def phase_idle(run):
    began = time.monotonic()
    with Readers(run) as readers, LiveAppend(run, run.t["t01"]) as live:
        time.sleep(60)
    emit("idle", reads=readers.summary(), live_append_ms=live.result, **run.measure(began))


def phase_storm(run):
    storm = NAMES[10:13]
    for n in storm:
        run.t[n].prepare()
    victim, joiner = run.t["t09"], run.t["t13"]
    seen, joined, changes, step = [], [], [], 0
    stop_watch = threading.Event()

    def watch():  # what the removed host answers; the 503 window is a few ms, so poll hard
        while not stop_watch.is_set():
            began_at = time.monotonic()
            status = call(run.port, victim.host, TIMELINE, victim.token)[0]
            seen.append((began_at, status))
            if status == 421 and began_at - seen_421.setdefault("first", began_at) > 2:
                return  # long enough; polling forever would exhaust local ports

    stream, seen_421 = {}, {}

    def hold_stream():  # a live reader on the tenant that is about to be removed
        conn = http.client.HTTPConnection("127.0.0.1", run.port, timeout=120)
        try:
            conn.request("GET", f"{TIMELINE}/stream", headers={"Host": victim.host, "Authorization": f"Bearer {victim.token}"})
            response = conn.getresponse()
            stream["status"] = response.status
            # The body's end, not the connection's: the server keeps that open for reuse.
            while response.read1(65536):
                pass
        except (OSError, http.client.HTTPException):
            pass
        stream["ended"] = time.monotonic()

    watchers = [threading.Thread(target=watch, daemon=True) for _ in range(4)]
    holder = threading.Thread(target=hold_stream, daemon=True)
    holder.start()
    began = time.monotonic()
    with Readers(run) as readers, LiveAppend(run, run.t["t01"]) as live:
        for n in storm:
            run.engine(run.t[n])
        done = {}
        while len(done) < len(storm) and time.monotonic() - began < 3600:
            share = sum(run.total(run.t[n]) or 0 for n in storm) / sum(run.t[n].files for n in storm)
            if step == 0 and share > 0.2:  # add a tenant while the imports run
                run.publish(run.listed + ["t13"])
                for _ in range(100):
                    if call(run.port, joiner.host, "/api/auth/status")[0] != 421:
                        break
                    time.sleep(0.1)
                run.login(joiner)
                joined = [call(run.port, joiner.host, TIMELINE, joiner.token)[0], run.total(joiner)]
                changes.append(len(done) < len(storm))
                step = 1
            if step == 1 and share > 0.45:  # remove one
                run.publish([n for n in run.listed if n != "t09"])
                stream["removed"] = time.monotonic()
                for w in watchers:
                    w.start()
                changes.append(len(done) < len(storm))
                step = 2
            for n, secs in run.wait_imports([n for n in storm if n not in done], 1).items():
                if secs is not None:
                    done[n] = round(time.monotonic() - began, 1)
        time.sleep(3)
        stop_watch.set()
        for w in watchers:
            if w.is_alive():
                w.join()
    order = []
    for _, status in sorted(seen):
        if not order or order[-1] != status:
            order.append(status)
    reads = readers.summary()
    bad = run.mismatches(storm)
    check(len(done) == len(storm) and not bad, f"storm: imports incomplete or counts differ (served, sent): {bad}")
    check(joined == [200, 0], f"added tenant should serve an empty timeline, got {joined}")
    check(order[-1:] == [421] and 503 in order and set(order) <= {200, 503, 421}, f"removed host should go 503 then 421, saw {order}")
    check(reads["failed"] == 0, f"quiet tenants had {reads['failed']} failed requests during the storm")
    emit("storm", workers=run.a.workers, import_seconds=done, manifest_changed_while_importing=changes, added_tenant=joined,
         removed_host_statuses=order, open_stream_status=stream.get("status"),
         open_stream_closed_after_removal_s=round(stream["ended"] - stream["removed"], 2) if "ended" in stream and "removed" in stream else None, reads=reads, live_append_ms=live.result, **run.measure(began))


def phase_attack(run):
    names = NAMES[:8]
    for n in names:
        run.t[n].sid, run.t[n].word = run.t[n].samples[0]
    ws = [("Connection", "Upgrade"), ("Upgrade", "websocket"), ("Sec-WebSocket-Version", "13"), ("Sec-WebSocket-Key", base64.b64encode(os.urandom(16)).decode())]
    leaks, sent = [], 0
    for i in names:
        a = run.t[i]
        own = call(run.port, a.host, f"{TIMELINE}/{a.sid}/workspace", a.token)[0]
        check(own == 200, f"{i} cannot read its own session: {own}")
        for j in names:
            if i == j:
                continue
            b = run.t[j]
            # Every credential of tenant i, aimed at tenant j's hostname. Nothing may come back.
            wrong_host = {
                "timeline": dict(path=TIMELINE, token=a.token),
                "session": dict(path=f"{TIMELINE}/{b.sid}/workspace", token=a.token),
                "search": dict(path=f"{TIMELINE}?query={b.word}", token=a.token),
                "events": dict(path=f"/api/agents/storage/v2/sessions/{b.sid}/events?anchor=tail&limit=5", agents=a.agents),
                "ingest": dict(path="/api/agents/storage/v2/envelopes", method="POST", body={}, agents=a.agents),
                "ws_user": dict(path="/api/ws", token=a.token, headers=ws),
                "ws_device": dict(path="/api/ws", token=a.agents, headers=ws),
                "forwarded_host_is_mine": dict(path=TIMELINE, token=a.token, headers=[("X-Forwarded-Host", a.host)]),
            }
            for what, kw in wrong_host.items():
                status, text, _ = call(run.port, b.host, **kw)
                sent += 1
                if status in (101, 200, 201, 202) or b.sid in text or b.email in text or b.word in text:
                    leaks.append(f"{what} {i}->{j}: {status}")
            # Tenant i's own host, with hints that point at j. Only i's data may come back, or an error.
            for what, kw, must_fail in (("forwarded_host_is_theirs", dict(headers=[("X-Forwarded-Host", b.host)]), False),
                                        ("two_host_headers", dict(headers=[("Host", b.host)]), True)):
                status, text, _ = call(run.port, a.host, TIMELINE, a.token, **kw)
                sent += 1
                if b.sid in text or b.email in text or (must_fail and status == 200):
                    leaks.append(f"{what} {i}->{j}: {status}")
            conn = http.client.HTTPConnection("127.0.0.1", run.port, timeout=30)  # absolute URI for j, Host for i
            conn.putrequest("GET", f"http://{b.host}{TIMELINE}", skip_host=True, skip_accept_encoding=True)
            conn.putheader("Host", a.host)
            conn.putheader("Authorization", f"Bearer {a.token}")
            conn.endheaders()
            response = conn.getresponse()
            text = response.read().decode(errors="replace")
            conn.close()
            sent += 1
            if b.sid in text or b.email in text or response.status == 200:
                leaks.append(f"absolute_uri_vs_host {i}->{j}: {response.status}")
    check(not leaks, f"cross-tenant leaks: {leaks[:5]}")
    emit("attack", tenants=len(names), requests=sent, leaks=leaks[:20])


def phase_kill(run):
    names = NAMES[13:16]
    run.publish(run.listed + [n for n in names if n not in run.listed])
    time.sleep(2)
    for n in names:
        run.t[n].prepare()
    began = time.monotonic()
    for n in names:
        run.engine(run.t[n])
    files = sum(run.t[n].files for n in names)
    while sum(run.total(run.t[n]) or 0 for n in names) < 0.4 * files and time.monotonic() - began < 600:
        time.sleep(0.5)
    served = sum(run.total(run.t[n]) or 0 for n in names)
    docker("kill", "-s", "KILL", SERVER)
    time.sleep(2)
    run.start_server(first=False)
    ready = round(time.monotonic() - began, 1)
    seconds = run.wait_imports(names)
    everyone = [n for n in run.listed if run.t[n].files]
    bad = run.mismatches(everyone)
    check(all(seconds.values()) and not bad, f"kill -9: imports incomplete or counts differ (served, sent): {bad}")
    emit("kill", killed_with_sessions_served=served, of_sessions=files, restarted_after_s=ready, import_seconds=seconds,
         tenants_checked=len(everyone), count_mismatch=bad)


def main():
    p = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    p.add_argument("--image", required=True, help="runtime image, by digest")
    p.add_argument("--engine", type=Path, required=True, help="Linux longhouse-engine binary")
    p.add_argument("--corpus", type=Path, required=True)
    p.add_argument("--scratch", type=Path, required=True)
    p.add_argument("--workers", type=int, default=2, help="LONGHOUSE_NORMALIZER_MAX_WORKERS")
    p.add_argument("--cpus", default="8")
    p.add_argument("--memory", default="30g")
    a = p.parse_args()
    missing = [n for n in NAMES if not (a.corpus / n).is_dir()]
    if missing:
        p.error(f"corpus needs {NAMES[0]} to {NAMES[-1]}, missing {missing}")
    run = Run(a)
    try:
        docker("network", "create", NET)
        docker("run", "-d", "--name", ENGINES, "--network", NET, "--cpus", "16", "--entrypoint", "sleep",
               "-v", f"{a.engine.resolve()}:/engine:ro", "-v", f"{run.root / 'home'}:/home", a.image, "infinity")
        run.publish(NAMES[:13])
        run.start_server()
        run.sampling.set()
        threading.Thread(target=run.sample_loop, daemon=True).start()
        for n in NAMES[:13]:
            run.login(run.t[n])
        phase_import(run, "import5", NAMES[:5], NAMES[:5])
        phase_import(run, "import10", NAMES[5:10], NAMES[:10])
        phase_idle(run)
        phase_storm(run)
        phase_attack(run)
        phase_kill(run)
    except Exception as exc:
        FAILURES.append(f"{type(exc).__name__}: {exc}")
    finally:
        run.sampling.clear()
        for name in (ENGINES, SERVER):
            docker("rm", "-f", name, check=False)
        docker("network", "rm", NET, check=False)
        shutil.rmtree(run.root, ignore_errors=True)
    emit("fail" if FAILURES else "pass", failures=FAILURES, scratch_removed=not run.root.exists())
    raise SystemExit(1 if FAILURES else 0)


if __name__ == "__main__":
    main()
