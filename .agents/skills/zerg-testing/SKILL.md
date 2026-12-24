---
name: zerg-testing
description: Run, debug or stabilize Longhouse tests - backend, frontend, Rust engine, core E2E (Playwright), iOS lanes, simlab, `make prove` real-provider cells - and clean up after proof runs. Use when choosing which make target proves a change, attributing a test failure, fixing flaky E2E, a hung Playwright browser install, or tearing down a QA run.
---

# Longhouse testing

Use Make targets, not raw runners (`make help`), and run the smallest test that proves the
change. Full suites run in CI.

| Change | Focused target |
|---|---|
| Backend | `make test TEST=tests_lite/<file>.py` |
| Web | `make test-frontend ARGS="src/path.test.ts"` |
| Rust engine | `make test-engine TEST="mod::tests::name"` |
| Launch-surface E2E | `make test-e2e`; one spec: `make test-e2e-single TEST=<spec>` |
| iOS | `make test-ios` |
| Web and iOS scroll stability | `make test-transcript-stability` |
| Contracts and generated files | `make validate` |
| Real provider behavior | `make prove` (below) |

Isolated goals dispatch themselves; run them alone, never in the same `make` call as `dev`
or `ship`. Receipts land in `artifacts/test-isolation/<run-id>/`. Details:
[maintainer testing runbook](../../../docs/runbooks/maintainer-testing.md).

Backend tests in `server/tests_lite/` have no shared conftest, one SQLite database per test,
HTTP overrides on `api_app` (not `app`), and no environment or settings read at import time.

## Real-provider cells: `make prove`

`make prove CELLS="claude/helm:tool pi_helm_steer_active" [SHA=<commit>]` runs real-provider
cells against any commit, pushed or not, with a scripted model and no credentials. Use it
before pushing a provider change. Cell syntax: header of `scripts/ops/prove.py`.

- `web/<provider>/<mode>[:thinking|tool|subagent]` films the turn in a browser; look at the
  contact sheet.
- `cache/<provider>` checks that the prompt cache survives a Console turn and a machine move.
  Run all six after changing a launcher, a restore path or anything added to a prompt.
- `ARGS=--dump-requests` keeps every request body sent to the scripted model.
- A `DIRTY` summary is a failure.
- No commit may change both the verifier (`server/zerg/qa/**`) and the code it judges;
  commit the verifier first.

## Attributing a failure

- **Inside a managed session, tests fail falsely.** Unset `LONGHOUSE_MANAGED_SESSION_ID`,
  `LONGHOUSE_COORDINATION_TOKEN` and `LONGHOUSE_RUN_ID`, then rerun.
- `test_broken_pool_cleanup_terminates_surviving_owned_child` is load-sensitive; rerun alone.
- Edits to shared budgets, response constructors or a module `__all__` need the full
  `tests_lite`, core E2E and `make validate-sdk`.
- New routes or response fields need `make generate-sdk` in the same change.
- A stale cargo build identity: `python3 scripts/build/generate_build_identity.py`.

## E2E

- Read `artifacts/test-isolation/<run-id>/files/` (`errors.txt`, `summary.json`,
  `test-results/`) first.
- Fix the cause: a `data-testid` for selector drift, a network response for readiness,
  isolated state per worker. Never a sleep; retries stay at 0.
- A CI failure that passes on rerun with no diff is quarantined the same day, with an issue.
- Never run `bunx playwright install`: it has hung for days. Use
  `make ensure-playwright-browser`. Scripts import the browser from
  `scripts/playwright-store-auto.mjs`, never from `playwright`.

## iOS

- Dispatched lanes need a clean, pushed revision. A filtered `make test-ios`
  (`IOS_TEST_SCHEMES`, `IOS_TEST_FILTER`) prints `PARTIAL run`; only the unfiltered run is
  the gate.
- To iterate on uncommitted code:
  `scripts/ops/bench.sh run 'make ios-unit TEST=LonghouseIOSTests/<Suite>[/<test>]'`. Never
  run a dispatched lane through `bench.sh`: it holds the lock that lane waits for.
- iOS CI does not gate deploys, so check the iOS job yourself when you touch `ios/`.
- David's phone is not a test device: install finished work on it (`zerg-ship`), and run
  tests on simulators.

## Recovery and terminal fidelity

- Delivery, reopen and network recovery: `make simlab-run` (`zerg-ui`).
- Provider terminal fidelity: `make test-console-served-state-e2e`,
  `make test-terminal-fidelity-web`, `make test-terminal-fidelity-ios`. A pass shows each
  expected reply exactly once and in order, the final reply rendered, the right mode, and
  the native source file unchanged. Server counts and API markers do not prove pixels.

## Cleanup

Whoever starts a resource stops it on every exit path, including what a subagent started.

- Use unique `mktemp -d` roots, record every PID and path you own, and trap
  `EXIT/INT/TERM`. Cap every loop, and never `curl -L` a `longhouse.ai` URL in one.
- Descendants reparented to PID 1 are still yours; re-read the process list after the
  controller exits.
- Test sessions set a hidden `launch_surface` (`test`, `e2e`, `qa`, `canary`, ...) on
  `POST /api/agents/sessions`. That hides the launch, not the timeline row: also end and
  archive the session.
- Deprovision hosted test tenants and undo allowlist or credential changes.
- If evidence cannot be retained, keep the isolation, mark cleanup failed, and say who owns
  it. Report anything kept on purpose.
