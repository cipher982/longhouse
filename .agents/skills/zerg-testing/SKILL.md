---
name: zerg-testing
description: Run, debug or stabilize Longhouse tests - backend, frontend, Rust engine, core E2E (Playwright), iOS dispatch lanes, simlab, `make prove` real-provider cells on cube-proof - and clean up after proof runs. Use when choosing which make target proves a change, attributing a test failure, fixing flaky E2E, a hung Playwright browser install, or tearing down a QA run.
---

# Longhouse testing

Use Make targets rather than raw runners (`make help` lists them), and run the
smallest test that proves the invariant. `test-ci`, `test-full`, full E2E, visual
suites and long Rust builds run in CI; run them locally only to diagnose, during a
CI outage or when David asks.

| Change | Focused target |
|---|---|
| Backend | `make test TEST=tests_lite/<file>.py` |
| Web | `make test-frontend ARGS="src/path.test.ts"` |
| Rust engine | `make test-engine TEST="mod::tests::name"` |
| Launch-surface E2E | `make test-e2e` (core plus accessibility, retries=0) |
| Web and iOS layout or scroll stability | `make test-transcript-stability` |
| Contracts and generated files | `make validate` |
| Real provider behavior | `make prove` (below) |

Backend tests in `server/tests_lite/` have no shared conftest, one SQLite database
per test, HTTP overrides on `api_app` (not `app`), and no environment or settings
read at import time. A bare `pytest tests_lite` must pass.

Goals matching `ISOLATED_GOALS` (top of the `Makefile`) never run on the host; they
dispatch to a disposable container, or to the wisp bench for native iOS and macOS.
Run them on their own, never in the same `make` invocation as a host goal like
`dev` or `ship`. Receipts land in `artifacts/test-isolation/<run-id>/`. How the
isolation works: [maintainer testing runbook](../../../docs/runbooks/maintainer-testing.md).

Heavy work mostly runs off the Mac: the isolated goals above in a container,
real-provider cells on `cube-proof`, and Docker goals on the `ci` VM with
`scripts/ops/remote.sh run 'make test'` (`remote.sh status` shows load). On the
Mac, `release` and `make dogfood-refresh` take the shared heavy-build lock
themselves; wrap any other cargo, xcodebuild or Docker build there in
`lockf /tmp/agents/longhouse-heavy-build.lock <command>`. Keep `release` and
`validate-build-identity` on the laptop. Each worktree builds its own cargo target; if cargo refuses a stale
build identity, run `python3 scripts/build/generate_build_identity.py`.

## Real-provider cells: `make prove`

`make prove CELLS="claude/helm:tool pi_helm_steer_active" [SHA=<commit>]` runs named
real-provider cells against any commit (default `HEAD`, pushed or not) on
`cube-proof`, with the CI-pinned provider versions and a credential-free scripted
model, and prints one `PASS|FAIL` line per cell. Use it before pushing a provider
change and before waiting on the Terminal Truth or provider nightly workflow.
Cell syntax, scenarios and how a run works: the header of `scripts/ops/prove.py`.

- Never run provider CLIs on this Mac or in David's workspace `cube-ws`; cube-proof
  exists for this.
- A web cell, `web/<provider>/<mode>[:thinking|tool|subagent]`, runs the same turn
  in headless Chromium on the commit's own web bundle and films it; its evidence is
  a contact sheet to look at (`zerg-ui`).
- A cache cell, `cache/<provider>`, answers "does this provider's prompt cache survive a
  Console turn and a move to another machine": two Machine Agents on one scratch host, a real
  continuation, and every request body compared prefix by prefix
  (`server/zerg/qa/continuation_cache_probe.py`, whose `MOVE_KEEPS_PREFIX` records each
  provider's known result). Run all six after changing a launcher, a restore path
  (`engine/src/archive_resume.rs`, `fork_staging.rs`) or anything Longhouse adds to a prompt.
  It reads what the CLI sends, not what a provider's servers bill.
- `ARGS=--dump-requests` keeps every request body Terminal Truth cells send to the scripted
  model under `model-requests/<group>/` in the evidence, for any other prompt question.
- A factory producer cell runs only if its producer is allow-listed in
  `PROOF_PRODUCERS` (`scripts/ops/prove.py`), which happens after a real run.
- A summary that says `DIRTY` instead of `cleanup clean` counts as a failure.
  Evidence lands in `/tmp/agents/prove/<run>/` and stays on the proof host 24 h.
- `make prove` timings with the engine cached: 33 to 38 s for one Console cell, 47 s for one Helm cell, 250 s fully
  cold. It exits 1 on any failed, unknown or unrunnable cell or a dirty cleanup. `TARGET=factory` and `TARGET=wisp`
  are not built and refuse by name. Terminal Truth groups run serially because the host is shared and the harness
  measures timing.
- The pre-push gate (`make prepush-gate`, `make ship ARGS=--gate`) is opt-in; its separation-of-duties part is not:
  no commit may change both the verifier (`server/zerg/qa/**`) and the code it judges, so commit the verifier first.
- Terminal Truth CI: every non-pass fails, provider versions are pinned in `scripts/ci/terminal-truth-providers.toml`,
  and a wrong row is rerun once alone (the first result stays in the record). The budget file is
  `schemas/terminal-truth-budget.json` and it is not raised without a new 20-run record.

## Attributing a failure first

- **Running tests from inside a managed session gives false failures.**
  `LONGHOUSE_MANAGED_SESSION_ID`, `LONGHOUSE_COORDINATION_TOKEN` and
  `LONGHOUSE_RUN_ID` in the shell make MCP and coordination clients attach extra
  headers, so tests asserting exact request arguments fail. Re-run with them unset.
- `test_raw_object_workers.py::test_broken_pool_cleanup_terminates_surviving_owned_child`
  is load-sensitive: passes alone, can fail in the full suite.
- A focused selection is not a gate for edits to shared budgets, response
  constructors or a module `__all__` (an edit there once replaced a neighbouring
  line instead of adding one). Run the full `tests_lite`, core E2E and
  `make validate-sdk`.
- New routes or response fields fail `validate-sdk` until `make generate-sdk`;
  regenerate in the same change.

## E2E

- Read failures first: `artifacts/test-isolation/<run-id>/files/` holds `errors.txt`,
  `summary.json` and `test-results/`. Then `make test-e2e-single TEST=<spec>`, then
  `VERBOSE=1`.
- Fix by cause: selector drift gets a `data-testid` in React; readiness waits on a
  network response, not optimistic UI; shared state is isolated per test and
  worker; helpers fail loudly; wait on conditions, never sleeps.
- Core E2E stays at retries=0. A CI failure that passes on rerun with no code diff
  is quarantined or moved out of the blocking lane the same day, with a tracking
  issue. Core E2E does not gate a runtime deploy, but a red run still owes that
  decision.

## Playwright browsers

Longhouse keeps its own browser store (`scripts/playwright-store.mjs`; on macOS
`~/Library/Caches/longhouse/playwright`), not Playwright's global `ms-playwright`
cache. Never run `bunx playwright install` here: it takes the shared global lock,
installs under whatever Node is first on PATH, and has hung on this Mac for days
(Playwright 1.57 never finishes extracting under Node 26, so the store installs
under Bun).

- A script takes its browser from the store module, never from `playwright`:
  `import { chromium } from "<rel>/scripts/playwright-store-auto.mjs"` (`webkit`
  from `playwright-store-auto-webkit.mjs`), with types from
  `import type { Page } from "playwright"`. Bun loads CommonJS Playwright before
  any ES module runs, so a direct `import { chromium } from "playwright"` looks in
  `~/.cache/ms-playwright` even after the store import. A Playwright config uses a
  bare `import "<rel>/scripts/playwright-store-auto.mjs"`.
  `scripts/tests/playwright-store.test.mjs` fails the build on either mistake.
- `make ensure-playwright-browser` installs by hand; `node scripts/playwright-store.mjs
  status` reports without installing.

## iOS lanes

Agents own iOS build, test and evaluation; Xcode.app is never in the loop. Use the
simulator first and a real device only for device-only behavior. iOS CI does not
gate deploys, so check the iOS job yourself when you touch `ios/`. David's iPhone
is not a test device; install there last (`make phone-deploy`, `zerg-ship`).

`make test-ios`, `ios-previews`, `ios-ui-shot`, `simlab-run` and `menubar-harness`
dispatch to the wisp runner (one job at a time under the bench lock, scratch
`HOME`). They need an authenticated `gh`, ssh to `wisp`, and a clean, pushed
revision; a dirty worktree is refused and there is no local fallback.

- Run them from the laptop, never through `bench.sh` (it holds the lock the job
  waits for). The bench (`scripts/ops/bench.sh run <cmd>`) is for lanes that build
  and boot locally: `sim.sh`, `simlab.py up/run`, `phone.sh`.
- The run's `head_sha` is `main`; wisp checks out your `source_sha`. Read the
  `source=<sha>` line the dispatcher prints.
- A filtered `make test-ios` (`IOS_TEST_SCHEMES`, `IOS_TEST_FILTER`) says
  `PARTIAL run`; only the unfiltered run is the gate. `make ios-unit` (hermetic, local
  simulator) is an iteration loop, not the gate. `make test-ios-helper` fails when
  the CI lanes stop covering the gate.

## Recovery and terminal fidelity

- Transcript delivery, stale client content, reopen, network recovery: simlab
  (`zerg-ui`). Server counts or an early render do not prove the client got the
  final reply.
- Real-provider terminal fidelity: `make test-console-served-state-e2e` with
  `make test-terminal-fidelity-web` and `make test-terminal-fidelity-ios`
  ([maintainer testing runbook](../../../docs/runbooks/maintainer-testing.md)). Real
  execution, rendered pixels and connection recovery are separate proof obligations.
  Acceptance: every pass needs the selected session identity, each expected assistant reply exactly once and in
  order, the final reply rendered, the right mode and control affordance, and no source mutation (SHA-256 of the native
  source before and after viewing). Synthetic Shadow recovery does not qualify real provider execution; a served API
  marker does not prove pixels; OCR of a user prompt does not prove an assistant reply; termination is not background
  suspension; a loopback failure is not a cellular simulation. Network recovery needs the observed disconnect and a
  fresh stream connection after restoration, with the offline reply rendered without a new session-open (a restored
  DOM alone is weaker and must be labelled so). A percentile needs repeated samples; one observation is never p95.
  Record failed or unavailable providers explicitly. `make simlab-run SCENARIOS="interrupted-client-recovery
  client-network-recovery"` is the deterministic recovery pair; `python -m zerg.cli.historical_convergence` qualifies
  that a cohort's search and embeddings reached captured target revisions.

## Waiting on GitHub

All agents share one GitHub rate budget. Follow the rules in `zerg-ship` ("Waiting
on GitHub"): no `gh run watch`, nothing faster than every 45 s. After `make ship`,
do not wait for CI at all.

## Proof-run cleanup

`~/git/zerg/AGENTS.md` makes cleanup part of acceptance: whoever starts a resource
owns it through teardown on success, failure, timeout and cancellation, including
what a subagent started. Preserve the maintainer's own simulators and services
(simulator specifics: `zerg-ui`, "Simulator hygiene").

- Give every background loop a completion condition and a cap. Never `curl -L`
  a `longhouse.ai` URL in a loop (redirects make it spin).
- Allocate unique `mktemp -d` roots, record every path and PID/PGID you own, and
  install an `EXIT/INT/TERM` trap. No fixed `/tmp` names.
- Reparented descendants (provider, bridge, shipper, catalog daemon, server with
  parent PID 1) are still yours. Stop them through the ownership record and
  re-read the inventory after the controller exits.
- Provider probes run on the bench, never on this Mac (`managed-provider-cli` says
  why), with `--no-session` or a disposable `--session-dir`. If a protocol ignores
  that, record the native session path and remove it in `finally`.
- Test and QA sessions declare a hidden `launch_surface` (`test`, `e2e`,
  `product-e2e`, `qa`, `ci`, `canary`, `factory_assurance`) on
  `POST /api/agents/sessions`; never rely on a human-looking title. Hidden is not
  cleanup, and launch-hidden is not timeline-hidden: retire the session (`ended_at`,
  no owned runs, absent from inventory) and prove provider and Machine Agent processes are dead.
- A QA cleanup receipt passes only after each run-owned Runtime Host session is
  hidden on the timeline, archived, and absent from the served agent inventory
  (`include_test=true` still shows a merely launch-hidden one). Record
  `canary_session_hidden: true`.
- Cleanup never depends on a downstream archive, backup or ingest worker. Delete a
  failed proof's evidence only after required source retention is verified. If
  retention fails, keep the isolation, mark cleanup failed, and report owner and
  removal condition.
- Keep only durable fixtures and the required receipt under ignored `artifacts/`;
  report anything retained with its owner and cleanup command. A screenshot does
  not replace closing the window, tab or simulator it came from.
- Hosted test tenants: deprovision and erase them, and undo any allowlist or
  credential change (`control-plane/docs/runbooks/hosted-operations.md`).
- Before declaring done, re-read `git status --short`, the owned process
  inventory, the hosted session inventory and `xcrun simctl list devices`. A green
  test or an exited wrapper is not proof. Report what you kept on purpose and who
  owns it.
