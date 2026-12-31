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
| Runtime Host | `make test-runtime-host` |
| Engine against a real Runtime Host | `make test-e2e-engine` |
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

## Self-host onboarding

Run `make test-e2e-onboarding` in Longhouse for source changes. Check the Launch Gate for
the installer and Verify Machine Upgrade for the signed Linux bundle. Linux needs an explicit
onboarding success in its upgrade receipt. That test pairs a device, imports one project,
restarts, searches and checks that the excluded project stayed local.

After a release changes setup, docs or import, also try the published path as a first-time
user. Run these commands in the paired control-plane checkout. See
`scripts/ops/stranger_vision.py` there for Linux prerequisites and subscription routes.
Check that paid overages and automatic balance use are off. Stop if you cannot establish that.
The desktop check uses no model. Run it first and fix driver failures before spending quota.

```sh
make stranger-vision ARGS="--check-desktop"
make stranger-vision ARGS="--model sol --seed vision-bb2e836bb697"
```

Sol is the default. Keep this walk manual and separate from CI. Use only synthetic data.
Read the printed private directory's `result.json`. Require a matching installed version,
`status=passed` and `teardown=true`. Inspect `final.png` for the requested conversation and
first reply. A one-time import can pass. Use the multi-machine stranger run for ongoing sync
and phone steering. Keep frames, typed commands and model logs private.

If the observer failed, inspect `steps.json` and the adjacent frames for the first wrong turn.
Distinguish a product failure from a model mistake or driver interruption. Keep failed
attempts. Check cleanup after interruptions and remove only the run's own resources.

For cost comparisons, run sequentially on the same release, runner commit, desktop image,
effort and step budget. Rotate model order across at least three shared seeds. Report passes
over attempts, actions, waits and elapsed time. Divide total estimated route cost across
attempts by verified successes. With zero successes or missing costs, leave it unknown.
`calls.jsonl` records each decision. `usage.list_usd` uses dated reference prices and includes
CLI overhead. Reasoning is part of output. Never add it twice or report estimates as charges.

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
  no state shared between tests. Each worker has its own Runtime Host and database
  (`e2e/tests/fixtures.ts`), so clearing data is safe. Never a sleep; retries stay at 0.
- A CI failure that passes on rerun with no diff is quarantined the same day, with an issue.
- Never run `bunx playwright install`: it has hung for days. Use
  `make ensure-playwright-browser`. Scripts import the browser from
  `scripts/playwright-store-auto.mjs`, never from `playwright`.

## iOS

- Run `make test-ios` from your checkout. It mirrors uncommitted edits directly to Wisp
  over SSH, takes the simulator lock once, and returns the receipt and results under
  `artifacts/test-isolation/`. No push, GitHub dispatch or local Xcode is needed.
  A filtered run (`IOS_TEST_SCHEMES`, `IOS_TEST_FILTER`) is partial. Run both schemes
  unfiltered for the full check. Never wrap this command in `bench.sh`.
- For a quick simulator iteration on Wisp use
  `scripts/ops/bench.sh run 'make ios-unit TEST=LonghouseIOSTests/<Suite>[/<test>]'`.
- Automatic iOS CI uses Wisp separately. A queued Actions job says nothing about the
  result of a direct run. Report the actual host and receipt for each. Other dispatched
  native lanes still require a clean, pushed revision.
- Test on simulators, never on David's phone. Landed work reaches it with `make ios-ship`
  (`zerg-ship`).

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
