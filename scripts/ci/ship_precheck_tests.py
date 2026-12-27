"""The isolated part of ship_precheck. Core E2E takes the same turns through a persistent host and Chromium."""

from __future__ import annotations

import json
import os
import subprocess
import sys
import tempfile
import xml.etree.ElementTree as ET
from concurrent.futures import ThreadPoolExecutor, as_completed
from pathlib import Path
from threading import Event

FIXTURE = Path("tests/fixtures/transcript-payload/continuity.json")
WEB_TESTS = (
    "src/shared/session/model/__tests__/presentTranscript.test.ts",
    "src/shared/session/model/__tests__/inputRows.test.ts",
    "src/shared/session/model/__tests__/sessionWorkspace.test.ts",
    "src/shared/transcript/__tests__/sync.convergence.test.ts",
    "src/shared/transcript/__tests__/window.test.ts",
    "src/features/session/chat/__tests__/buildOutboxEntries.test.ts",
    "src/features/session/chat/__tests__/useSessionInputQueries.test.tsx",
    "src/embeds/ios-transcript/__tests__/projection.test.ts",
    "src/features/session/__tests__/transcriptPersistence.test.ts",
)


def rebuild(binary: str, provider: str, chunks: list, spool: Path) -> list[dict]:
    """Issue the host's byte-offset EpochRequest against the actual normalize worker."""
    session = "00000000-1111-4222-8333-444444444444"
    start = chunks[0][0]["timestamp"]
    identity = {"format": "jsonl", "location_session_id": session, "codex_rollout": provider == "codex"}
    envelopes = []
    with spool.open("wb") as stream:
        for chunk in chunks:
            offset = stream.tell()
            records = []
            for record in chunk:
                line = (json.dumps(record) + "\n").encode()
                records.append({"source_position": stream.tell(), "length": len(line)})
                stream.write(line)
            envelopes.append({
                "range_start": offset, "range_end": stream.tell(), "records": records,
                "facts": [{"kind": "capture.witness", "at": start, "source_position": offset,
                           "payload": {"identity": identity, "fallback_time": start}}],
            })
    request = {
        "provider": provider, "session_id": session, "source_epoch": session, "epoch_opened_at": start,
        "range_kind": "byte_offset", "spool": str(spool), "envelopes": envelopes,
    }
    output = subprocess.check_output([binary], input=json.dumps(request) + "\n", text=True)
    messages = [json.loads(line) for line in output.splitlines()]
    if not messages or not messages[-1].get("done") or messages[-1].get("envelope_count") != len(chunks):
        raise SystemExit(f"{provider} incomplete rebuild: {messages[-1:]}")
    answers = [message["envelope"] for message in messages if "envelope" in message]
    if len(answers) != len(chunks):
        raise SystemExit(f"{provider} returned {len(answers)} envelopes, expected {len(chunks)}")
    rows = []
    for answer in answers:
        if "error" in answer or answer["render"].get("withheld"):
            raise SystemExit(f"{provider} envelope at {answer['range_start']}: {answer.get('error', 'withheld')}")
        rows.extend(answer["render"]["records"])
    return [row for row in rows if row["role"] in ("user", "assistant")]


def normalizer(tmp: Path) -> None:
    # Building the production worker uses only the parser closure. The engine suite
    # also compiles the Machine Agent, which takes longer than the ship budget.
    cargo = ["python3", "scripts/build/cargo.py"]
    target = ["--profile", "ci-test", "--bin", "longhouse-normalizer"]
    subprocess.run(["python3", "scripts/build/generate_build_identity.py"], check=True)
    subprocess.run([*cargo, "exec", "--", "build", "--manifest-path", "engine/Cargo.toml", "--locked", *target], check=True)
    binary = subprocess.check_output([*cargo, "artifact", *target], text=True).strip()
    case = json.loads(FIXTURE.read_text())
    for provider in ("claude", "codex"):
        chunks = case[provider]
        whole = [[record for chunk in chunks for record in chunk]]
        ids = None
        for shape, envelopes in (("chunked", chunks), ("whole", whole)):
            rows = rebuild(binary, provider, envelopes, tmp / "spool")
            actual = [[row["role"], row["content_text"]] for row in rows]
            if not actual or actual != case["expected"]:
                raise SystemExit(f"{provider} {shape}: expected {case['expected']}, got {actual}")
            current = [row["event_id"] for row in rows]
            if len(set(current)) != len(current) or (ids is not None and ids != current):
                raise SystemExit(f"{provider} {shape}: repeated or unstable row ids: {ids} -> {current}")
            ids = current
        print(f"{provider}: {len(case['expected'])} transcript rows agree across chunked and whole rebuilds")


def web(tmp: Path) -> None:
    report = tmp / "vitest.json"
    subprocess.run([
        "bun", "run", "test", "--", "--run", "--silent", "--maxWorkers=100%",
        "--reporter=default", "--reporter=json", f"--outputFile.json={report}", *WEB_TESTS,
    ], cwd="web", check=True)
    results = json.loads(report.read_text())["testResults"]
    passed = {
        row["name"] for row in results
        if row["assertionResults"] and all(t["status"] == "passed" for t in row["assertionResults"])
    }
    missing = [name for name in WEB_TESTS if str(Path("web", name).resolve()) not in passed]
    if missing:
        raise SystemExit(f"Missing or skipped tests in {missing}")


def backend(tmp: Path, tests: list[str]) -> None:
    # The full backend launcher compiles the runtime even for pure Python tests.
    # The same graph as the pre-push gate finds indirect users of those binaries.
    from backend_select import select

    native = select(Path.cwd(), [
        "server/zerg/qa/runtime_host.py", "server/zerg/provider_contract/catalogd_process.py",
        "server/tests/integration/test_rust_runtime_inprocess.py",
    ])
    files = [f.removeprefix("server/") for f in tests]
    deferred = [f for f in files if native.full or f in native.tests]
    if deferred:
        print("deferred: needs runtime binaries: " + ", ".join(deferred), flush=True)
    ready = [f for f in files if f not in deferred]
    if not ready:
        return
    report = tmp / "pytest.xml"
    subprocess.run([
        "uv", "run", "--extra", "dev", "pytest", "-x", "-q", "--tb=short", "-p", "no:warnings",
        f"--junitxml={report}", *ready,
    ], cwd="server", env={**os.environ, "TESTING": "1"}, check=True)
    cases = ET.parse(report).findall(".//testcase")
    if not cases or any(case.find("skipped") is not None for case in cases):
        print("deferred: some selected backend tests did not run", flush=True)


def catalog() -> None:
    # Select the server package so dependency features match the warm image.
    # --lib runs both catalog suites without compiling the server binary.
    proc = subprocess.run(
        ["cargo", "test", "--locked", "--offline", "--profile", "ci-test", "-p", "longhouse-catalogd",
         "-p", "longhouse-catalog-core", "-p", "longhouse-runtime", "--lib"],
        cwd="runtime-host", env={**os.environ, "CARGO_TARGET_DIR": "/work/.build/runtime-host-target"},
        stdout=subprocess.PIPE, text=True,
    )
    print(proc.stdout, flush=True)
    proc.check_returncode()
    if proc.stdout.count("test result: ok.") < 2 or "test result: ok. 0 passed" in proc.stdout:
        raise SystemExit("Expected both catalog test suites to run")


def client_and_parser(tmp: Path, selected: list[str], stop: Event) -> None:
    # Let a fast failure stop the parser build.
    if "web" in selected:
        web(tmp)
    tests = [arg for arg in selected if arg.startswith("server/tests_lite/")]
    if tests and not stop.is_set():
        backend(tmp, tests)
    if "normalizer" in selected and not stop.is_set():
        normalizer(tmp)


def run_selected(tmp: Path, selected: list[str]) -> None:
    # Catalog uses a separate Cargo target directory. Overlap that build with
    # the other checks inside the same guest, CPU quota and wall-clock limit.
    with ThreadPoolExecutor(max_workers=2) as pool:
        stop = Event()
        checks = [pool.submit(client_and_parser, tmp, selected, stop)]
        if "catalog" in selected:
            checks.append(pool.submit(catalog))
        failures = []
        for check in as_completed(checks):
            try:
                check.result()
            except (Exception, SystemExit) as error:
                stop.set()
                # Emit before joining the other check. Its timeout must never
                # turn an observed failure into a skip.
                print(f"focused tests failed: {error}", flush=True)
                failures.append(str(error))
        if failures:
            raise SystemExit("\n".join(failures))


if __name__ == "__main__":
    selected = sys.argv[1:]
    if not selected or any(arg not in {"web", "normalizer", "catalog"} and not arg.startswith("server/tests_lite/") for arg in selected):
        raise SystemExit("Expected a focused test selection")
    if subprocess.call(["python3", "scripts/qa/test_boundary.py"]):
        raise SystemExit("Run through ship_precheck.py in the isolated test environment")
    with tempfile.TemporaryDirectory() as tmp:
        run_selected(Path(tmp), selected)
    print("focused tests complete")
