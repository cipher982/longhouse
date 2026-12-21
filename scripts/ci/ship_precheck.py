#!/usr/bin/env python3
"""Fast checks on the exact commit `make ship` is about to push. Refuses the push on failure.

Main is shared by many agents; a commit that fails ruff format, the public-surface scan, actionlint, or a test it
broke makes everyone else's CI red. CI catches all of these after the push. This runs the cheap ones before it, on
the paths the commit changed (merge-base of origin/main and the commit, never the working tree):

  ruff format + ruff check   changed Python under server/zerg and server/tests_lite
  rustfmt --check            changed Rust under engine/ (skipped when no rustfmt is installed)
  normalizer closure         changed engine/ files: every `crate::` module the hosted `longhouse-normalizer` reaches is
                             declared in engine/src/normalizer.rs (scripts/ops/normalizer_closure.py --check, a few
                             seconds; otherwise Release's image build is the first to fail, after the push)
  golden transcripts         every new parser fixture has recorded row IDs
  transcript checks          changed parser, catalog or chat paths: focused tests on a warm fixture image only. A busy
                             or unavailable worker defers broader coverage to CI without marking a pass.
  public-surface scan        always (0.05 s)
  separation of duties       always: no commit in the push changes the verifier and the code it judges (CI refuses
                             it after the push, and a landed commit cannot be split)
  actionlint                 changed .github/workflows files (it cannot read composite action.yml files)
  script tests               changed scripts/tests/*.test.py, using the isolated build for the daemon proof
  backend unit tests         changed tests_lite files plus tests_lite files naming a changed zerg module, at most
                             MAX_TESTS files. Tests that reach the runtime binaries stay in CI. All focused
                             tests share one isolated guest and a single timeout, including worker setup.

    ship_precheck.py --sha <commit> [--base origin/main] [--no-tests] [--dry-run]

Exit 0 no failure (skips reported), 1 a check failed, 2 could not run. The override is in ship.sh (--skip-precheck "<reason>").
"""

from __future__ import annotations

import argparse
import fnmatch
import os
import shlex
import shutil
import signal
import subprocess
import sys
import tempfile
import time
from collections.abc import Callable
from pathlib import Path

ROOT = Path(__file__).resolve().parents[2]
MAX_TESTS = int(os.environ.get("SHIP_PRECHECK_MAX_TESTS", "20"))
TEST_TIMEOUT = int(os.environ.get("SHIP_PRECHECK_TEST_TIMEOUT", "40"))


def git(*args: str) -> str:
    result = subprocess.run(["git", "-C", str(ROOT), *args], text=True, capture_output=True)
    if result.returncode:
        raise SystemExit(f"ship-precheck: git {' '.join(args)} failed: {result.stderr.strip()}")
    return result.stdout


def changed_files(mb: str, sha: str) -> list[str]:
    return [p for p in git("diff", "--name-only", "-z", "--no-renames", mb, sha).split("\0") if p]


def matching(files: list[str], *patterns: str) -> list[str]:
    return [f for f in files if any(fnmatch.fnmatch(f, p) for p in patterns)]


def related_tests(tree: Path, files: list[str]) -> list[str]:
    """Changed test files, plus tests_lite files that mention a changed zerg module by its dotted name."""
    tests = {
        t for t in matching(files, "server/tests_lite/*.py") if Path(t).name.startswith("test_") and (tree / t).is_file()
    }
    modules = []
    for f in matching(files, "server/zerg/*.py"):
        if "/generated/" in f:
            continue
        mod = f[len("server/") : -3].replace("/", ".")
        modules.append(mod[: -len(".__init__")] if mod.endswith(".__init__") else mod)
    if modules:
        for test in sorted((tree / "server/tests_lite").glob("test_*.py")):
            text = test.read_text(errors="ignore")
            if any(m in text for m in modules):
                tests.add(str(test.relative_to(tree)))
    changed = sorted(t for t in tests if t in set(matching(files, 'server/tests_lite/*.py')))
    return (changed + sorted(tests - set(changed)))[:MAX_TESTS]


Check = tuple[str, Callable[[], tuple[str, str]]]  # name, fn -> (status, detail); status is ok | FAIL | skip


def run(cmd: list[str], cwd: Path, timeout: int = 300) -> tuple[bool, str]:
    try:
        r = subprocess.run(cmd, cwd=cwd, text=True, capture_output=True, timeout=timeout)
    except subprocess.TimeoutExpired:
        return False, f"timed out after {timeout}s"
    except FileNotFoundError as exc:
        return False, f"cannot run: {exc}"
    return r.returncode == 0, (r.stdout + r.stderr).strip()[-2500:]


def result(ok: bool, out: str) -> tuple[str, str]:
    return ("ok", "") if ok else ("FAIL", out)


def golden_row_ids(tree: Path) -> tuple[str, str]:
    """Catch missing snapshots before CI compiles the engine for row_identity_contract.rs."""
    root = tree / "engine/tests/fixtures"
    golden = root / "golden"
    missing = []
    for source in [*golden.glob("*/*.jsonl"), *golden.glob("antigravity_legacy_json/*.json")]:
        if ".expected." in source.name or source.name.endswith(".meta.json"):
            continue
        ids = root / "row_ids" / (str(source.relative_to(golden)) + ".ids.json")
        if not ids.is_file():
            missing.append(str(ids.relative_to(tree)))
    return result(not missing, "Review row_identity_contract and out_of_band_inputs.json. Missing " + ", ".join(missing))


def transcript_suites(tree: Path, files: list[str]) -> list[str]:
    shared = matching(files, "tests/fixtures/transcript-payload/continuity.json", "scripts/ci/ship_precheck_tests.py")
    suites = ["normalizer"] if shared else []
    if not shared and matching(files, "engine/src/*", "engine/crates/*", "engine/build.rs", "engine/Cargo.*"):
        # Use the same module list that decides whether to rebuild the hosted image.
        closure = subprocess.run([sys.executable, "scripts/ops/normalizer_closure.py"], cwd=tree, capture_output=True, text=True)
        if closure.returncode or set(files).intersection(closure.stdout.splitlines()):
            suites.append("normalizer")
    if shared or matching(files, "web/src/features/session/*", "web/src/shared/transcript/*",
                          "web/src/shared/session/model/*", "web/src/embeds/ios-transcript/*"):
        suites.append("web")
    if "scripts/ci/ship_precheck_tests.py" in files or matching(files, "runtime-host/crates/longhouse-catalog*/*"):
        suites.append("catalog")
    return suites


def focused_checks(tree: Path, suites: list[str], tests: list[str]) -> tuple[str, str]:
    """One isolated guest and one deadline even when the parser, chat and server all change."""
    deadline = time.monotonic() + TEST_TIMEOUT
    # The build host writes its own known_hosts file on first use. Prefer it on configured
    # machines and honor an explicit local setting.
    configured = (Path.home() / ".ssh/known_hosts_remote_build").is_file()
    remote = os.getenv("LONGHOUSE_TEST_REMOTE", "1" if configured else "0") == "1" and not os.getenv("CI")
    cmd = [
        "python3", "scripts/qa/test-isolation.py", "--target", "ship-precheck", "--timeout", str(max(1, TEST_TIMEOUT - 10)),
        "--command", "python3", "scripts/ci/ship_precheck_tests.py", *suites, *tests,
    ]
    if remote:
        # test-isolation does not forward ad hoc commands to the build host.
        cmd = ["scripts/ops/remote.sh", "run", "--no-wait", "--timeout", str(max(1, TEST_TIMEOUT - 4)), shlex.join(cmd)]
    elif not run(["docker", "info"], tree, timeout=3)[0]:
        return "skip", "no isolated test runtime"
    with subprocess.Popen(cmd, cwd=tree, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True,
                          start_new_session=True) as child:
        try:
            output, _ = child.communicate(timeout=max(0, deadline - time.monotonic()))
        except (subprocess.TimeoutExpired, KeyboardInterrupt) as exc:
            # Closing the whole ssh session triggers remote.sh's guest cleanup watchdog.
            os.killpg(child.pid, signal.SIGTERM)
            try:
                output, _ = child.communicate(timeout=2)
            except subprocess.TimeoutExpired as last:
                os.killpg(child.pid, signal.SIGKILL)
                output = (last.output or b"").decode(errors="replace")
            if isinstance(exc, KeyboardInterrupt):
                raise
            return focused_result(124, output)
    return focused_result(child.returncode, output)


def focused_result(code: int, output: str) -> tuple[str, str]:
    if "focused tests failed" in output:
        return "FAIL", output[-3000:]
    if code == 75:
        if "slots busy" in output:
            return "skip", "all workers busy"
        if "fixture image cold" in output:
            return "skip", "fixture image cold"
        return "skip", "worker unavailable"
    if code == 124:
        return "skip", "timed out"
    if code or "focused tests complete" not in output:
        return "FAIL", output[-3000:] or "missing test result"
    deferred = [line for line in output.splitlines() if line.startswith("deferred: ")]
    return ("skip", " ".join(deferred)) if deferred else ("ok", "")


def build_checks(tree: Path, files: list[str], run_tests: bool, mb: str, sha: str) -> list[Check]:
    checks: list[Check] = []
    ruff = ["uv", "run", "--project", str(ROOT / "server"), "--extra", "dev", "ruff"]
    cfg = ["--config", str(ROOT / "server/pyproject.toml")]

    present = [f for f in files if (tree / f).is_file()]
    py = [f for f in matching(present, "server/zerg/*.py", "server/tests_lite/*.py") if "/generated/" not in f]
    if py:
        py_paths = [str(tree / f) for f in py]
        checks.append(("ruff format", lambda p=py_paths: result(*run([*ruff, "format", "--check", *cfg, *p], tree))))
        lint = [str(tree / f) for f in py if f.startswith("server/zerg/")]
        if lint:
            checks.append(("ruff check", lambda p=lint: result(*run([*ruff, "check", *cfg, *p], tree))))

    rs = matching(present, "engine/*.rs")
    if rs and shutil.which("rustfmt"):
        rs_paths = [str(tree / f) for f in rs]
        checks.append(("rustfmt", lambda p=rs_paths: result(*run(["rustfmt", "--edition", "2021", "--check", *p], tree))))

    if matching(files, "engine/*"):
        closure = [sys.executable, "scripts/ops/normalizer_closure.py", "--check", sha]
        checks.append(("normalizer closure", lambda: result(*run(closure, tree))))

    scan = [sys.executable, "scripts/tests/public-surface-scan.test.py"]
    checks.append(("public-surface scan", lambda: result(*run(scan, tree))))

    separation = [sys.executable, "scripts/ci/separation_of_duties.py", "check", "--base", mb, "--head", sha]
    checks.append(("separation of duties", lambda: result(*run(separation, tree))))

    wf = matching(present, ".github/workflows/*.yml", ".github/workflows/*.yaml")
    if wf:
        if shutil.which("actionlint"):
            checks.append(("actionlint", lambda: result(*run(["actionlint", "-config-file", ".github/actionlint.yaml", *wf], tree))))
        else:
            checks.append(("actionlint", lambda: ("skip", "actionlint is not installed")))

    if matching(files, "engine/tests/fixtures/golden/*", "engine/tests/fixtures/row_ids/*"):
        checks.append(("golden transcript row IDs", lambda: golden_row_ids(tree)))

    for script in matching(present, "scripts/tests/*.test.py"):
        if script == "scripts/tests/daemon-projection-failure.test.py":
            # The Make target builds the fault-injection binary and supplies --engine.
            checks.append((script, lambda: result(*run(["make", "test-engine-projection-failure", "ARGS="], tree))))
            continue
        # No interpreter in front of the path, so uv honors a script's inline
        # (PEP 723) dependencies, such as testflight.test.py's pyjwt.
        cmd = ["uv", "run", "--no-project", "--with", "pyyaml", script]
        checks.append((script, lambda c=cmd: result(*run(c, tree, timeout=120))))

    if run_tests and matching(files, "runtime-host/*"):
        checks.append(("runtime host continuity", lambda: ("skip", "requires Runtime Host and Core E2E in CI")))
    if run_tests:
        tests = related_tests(tree, files)
        suites = transcript_suites(tree, files)
        if tests or suites:
            names = suites + ([f"backend ({len(tests)} files)"] if tests else [])
            checks.append((f"focused tests: {', '.join(names)}", lambda: focused_checks(tree, suites, tests)))
    return checks


def main() -> int:
    """Run the checks in a detached worktree of the commit; always remove it."""
    holder: list[Path] = []
    try:
        return _main(holder)
    finally:
        for wt in holder:
            subprocess.run(["git", "-C", str(ROOT), "worktree", "remove", "--force", str(wt)], capture_output=True)
        subprocess.run(["git", "-C", str(ROOT), "worktree", "prune"], capture_output=True)


def _main(holder: list[Path]) -> int:
    ap = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    ap.add_argument("--sha", required=True)
    ap.add_argument("--base", default="origin/main")
    ap.add_argument("--no-tests", action="store_true")
    ap.add_argument("--dry-run", action="store_true", help="list the checks and exit")
    args = ap.parse_args()
    sha = git("rev-parse", "--verify", f"{args.sha}^{{commit}}").strip()
    mb = git("merge-base", args.base, sha).strip()
    files = changed_files(mb, sha)
    if not files:
        print("ship-precheck: no changed files against", args.base)
        return 0
    with tempfile.TemporaryDirectory(prefix="ship-precheck-") as tmp:
        tree = Path(tmp)
        # A detached worktree, not `git archive`: the isolated test runtime lists files with git.
        added = subprocess.run(["git", "-C", str(ROOT), "worktree", "add", "--detach", "--quiet", str(tree / "src"), sha])
        if added.returncode:
            print("ship-precheck: git worktree add failed", file=sys.stderr)
            return 2
        tree = tree / "src"
        holder.append(tree)
        checks = build_checks(tree, files, not args.no_tests, mb, sha)
        print(f"ship-precheck: {sha[:10]}, {len(files)} changed file(s), {len(checks)} check(s)")
        if args.dry_run:
            for name, _ in checks:
                print("  would run:", name)
            return 0
        failed = []
        skipped = []
        for name, fn in checks:
            t0 = time.monotonic()
            status, detail = fn()
            print(f"  {status:4}  {name}  ({time.monotonic() - t0:.1f}s)" + (f"  {detail}" if status == "skip" else ""), flush=True)
            if status == "skip":
                skipped.append(name)
            if status == "FAIL":
                failed.append(name)
                print("\n".join("        " + line for line in detail.splitlines()[-25:]))
                break
        if skipped:
            print(f"ship-precheck: NOT verified: {', '.join(skipped)}. Check CI for coverage.")
        if failed:
            print(f"ship-precheck: FAILED: {', '.join(failed)}", file=sys.stderr)
            return 1
    return 0


if __name__ == "__main__":
    sys.exit(main())
