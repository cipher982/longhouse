---
name: zerg-ship
description: Land and ship a Longhouse change (the `cowbell` flow) - push an exact SHA, watch the Release workflow, read Hosted Live QA, decide whether a CLI release, TestFlight build, phone install or local dogfood refresh is also needed. Use when pushing to main, answering "is it deployed", main is red, rolling back, or promoting or releasing by hand.
---

# Ship a change

This skill owns the rings, how to land in the shared checkout, which command moves
which surface and how to read the result. The CLI release procedure is
[RELEASE.md](../../../RELEASE.md). What a host runs right now:
`make deploy-status` or `curl -sL https://<host>/api/health` (`build.commit`).

## Rings

Release starts planning as soon as it owns the deployment queue. Newer pushes
can replace a waiting run. A waiting runtime image can build while the current
release uses the canary. Read the served commit to see which changes arrived.

| Ring | Surface | Moves when |
|---|---|---|
| Dogfood | the maintainer's own tenant | every `main` push that changes a runtime input, queued when the image is built (fast lane). A schema range waits for green CI and the canary first (schema lane) |
| Machines | the engine and CLI on development machines | check the served commit each minute (`make dogfood-autorefresh`) and rebuild on AC power when local inputs changed |
| Canary | the one canary tenant (newest active `release-canary-*` on the canary control plane; `canary_tenant.py resolve`) | every push that changes a runtime input, beside dogfood |
| QA (not a ring) | the same canary tenant, after the canary job of the same release | Release runs Hosted Live QA there when the range touches a dogfood-sensitive path. The nightly QA gets its own disposable `rh-*` tenant instead |
| User tenants | every tenant except dogfood and demo | only the manual Promote User Tenants workflow (below); Release never moves them. The image new signups start on is separate: `advance-signup-default.yml` moves it every six hours to the newest soaked, canary-green commit, and the control plane refuses signups if it goes stale |
| Packages | binaries, runtime daemons, notarized DMG | Cut Release, nightly, when something that ships changed. Nobody waits on it |

On a push to main, Release compares the entire range since the served commit.
Read the summary for the files that triggered the build. Its gates are in `scripts/ops/release_plan.py`. A **schema range**
(`schema_paths` in `scripts/ops/dogfood-sensitive-paths.toml`, or an added or
removed `*_GENERATION` marker under `server/zerg/catalogd/`) waits in Plan for
green CI, then deploys dogfood only after the canary (and QA and Terminal Truth
when they apply), because swapping the image back does not undo a migration. Its
dogfood deploy is schema-affecting: the control plane stops the tenant, takes a
recovery point of the databases (content-addressed object stores are referenced,
not copied), runs migrations, and if the candidate fails before reopen it restores
the recovery point and restarts the old image. The
planner decides this from the diff; an agent never has to. A schema deploy stops the dogfood tenant
for the recovery point and migration, so it never starts during working hours: outside the
quiet window (repository variable `DOGFOOD_SCHEMA_WINDOW`, default
`02:00-06:00 America/Chicago`) the run summary says "Schema deploy to dogfood is WAITING",
the canary still runs, the schema-lane job is skipped, and `schema-window.yml` dispatches the
release inside the window. To deploy one now:
`gh workflow run release.yml -f sha=<sha> -f dogfood=true -f schema_now=true -f schema_now_confirm=<today's UTC date, YYYY-MM-DD>`
(without the date Plan fails). **An agent dispatches `schema_now` only when David asks for it in that session, never on its own**, because it stops the dogfood tenant
outside the quiet window. Before it pushes a schema range, `make ship` prints `SCHEMA CHANGE` with the
paths and the expected pause (about 75 s of closed writes on dogfood, sometimes 10+ min); it
never blocks. Tell David when you see it. While such a
range is unserved, newer fast-lane commits wait behind it too (dogfood never moves past an
unserved schema change). The control plane
rolls back an image that fails readiness. A red main after a fast deploy is fixed
forward. One release runs at a time and is never cancelled; a newer push replaces
a waiting one. The control plane normally spaces dogfood deployment starts
by at least 15 minutes. Canary and rollback are exempt. After dogfood reopens, the deploy job polls
`/api/health/served` (the reads a timeline and session page run) for 5 minutes and
fails with an ops alert if the session list does not come back; it never rolls back
by itself. An engine change restarts the tenant only when it touches a file the hosted
`longhouse-normalizer` compiles: the `mod` list in `engine/src/normalizer.rs` and
what those modules reach (`scripts/ops/normalizer_closure.py` prints it). Daemon,
CLI commands, launchers, tests and docs do not restart it. The compiler proves the
list: a module the normalizer needs but the list lacks fails the image build. Code the
normalizer runs belongs in `engine/src/normalize/` or `engine/src/pipeline/`; when the
build asks for a shipper, bridge, daemon or control-channel module, move the code it uses
into those trees rather than adding the module to the list. Sauron pages when David's machines stop shipping after a dogfood
cutover.

## Which lane a change needs

| Change touches | Lane | What moves it |
|---|---|---|
| `server/`, `web/`, `engine/`, `config/`, runtime Dockerfile | Hosted runtime | Release checks the runtime inputs above. Confirm the live commit with `make deploy-status`. |
| `longhouse` CLI, hooks, installer, `longhouse machine repair`, engine, Desktop App | Machines | An agent-only change waits for a later hosted deployment or an explicit refresh. Packages for other users come from the nightly Cut Release; `make release` cuts one by hand. |
| `ios/` (including the generated `ios/Resources/Transcript/transcript.html`) | David's phone | `make phone-deploy` (below). Never a hosted deploy. |
| Control plane | Not this repo | `~/git/zerg/control-plane`, its README ("Production activation and rollback"). |

A commit that spans lanes needs each lane run and verified on its own.

## Land (`cowbell`)

1. Work in a worktree:
   `git -C ~/git/zerg/longhouse worktree add ~/git/_wt/longhouse-<name> -b <name> origin/main`,
   and `touch .wt-keep` while it is live. Commit explicit paths
   (`git commit -o <paths>`). After landing remove `.wt-keep`, the worktree and
   the branch.
2. Pick the task SHA: commit uncommitted work now, otherwise the latest commit
   that represents the task, even if already pushed.
3. Run the focused tests for the changed behavior (a CSS change needs a web proof,
   not engine tests). `make ship` runs `scripts/ci/ship_precheck.py` on the exact commit
   before any push to main (ruff format and check, rustfmt, public-surface scan,
   actionlint and changed script tests). On a warm worker the selected parser,
   catalog, chat and Python tests share one 40-second budget. Failures stop the push
   with exit 4. A skip leaves coverage unverified until CI runs. The
   override is `ARGS='--skip-precheck "<reason>"'`; it is printed and appended to
   `<git-common-dir>/ship-overrides.log`. The heavier CI lanes still run after the push
   and a red main is fixed forward. Optional pre-flight on the `ci` VM:
   `make prepush-gate`, `make ship ARGS=--gate` or
   `LONGHOUSE_PREPUSH_GATE=run git push`. Real-provider cells: `make prove`
   (`zerg-testing`).
4. For a request to land on main, run `make ship SHA=<full-sha>` and report
   the landed SHA. Sauron watches every main push, including pushes without
   registration. It retries confirmed infrastructure failures once and assigns
   unresolved failures to a single repair session. Waiting does not transfer ownership.
5. For a request to go live, wait in-turn with `make ship-watch SHA=<full-sha>`
   (or `make ship SHA=<full-sha> WAIT=1`) and then verify the live commit via
   `make deploy-status` or `/api/health`. Do not register background session
   callbacks (`LIVE=` was removed). Keep ownership through the feature smoke
   test and report any hold. A green workflow can skip a deployment. Verify the
   actual feature on the requested surface, including any separate phone,
   package or public site publish. Use `make ui-capture` with a fixture for an
   early web preview and identify it as a preview.
6. From a topic worktree, rebase onto `origin/main` first and pass
   `ARGS="--branch main"`; otherwise `ship` pushes the topic branch and nothing
   deploys.
7. If another agent pushed first, `ship` replays your commits on the newest
   `origin/main` in memory and pushes that, so the landed SHA differs from yours;
   the watch follows the landed one. Exit 5 means a real conflict (files named,
   nothing pushed). Without `WAIT`, exit 0 means the push stood, not that CI
   passed; non-zero means ship failed, never report it as success.

Land with `make ship`, never a hand-built `git push` chain. When you chain any
gates yourself, use `&&`, never `;`, and never pipe a gate into `tail` or `grep`
before `&&` (the pipe hides its exit status).

## Shared-checkout and CI rules

- Pre-commit fixes mechanical problems (format, whitespace, the provider contract
  digest and census) and stages the fix into the same commit; `git show --stat
  HEAD` shows what it added. It refuses when the file also has unstaged changes.
  It never autofixes lint.
- Never run a `--fix` linter over a directory (it deletes pytest fixtures it
  thinks are unused); format only files you edited. `rustfmt <file>` follows
  `mod` declarations, so check `git status` after it.
- CI is shared and runs on David's runners (Linux lanes on `ci-*`). macOS release,
  install and TestFlight jobs and the iOS tests run on GitHub-hosted Macs (free on the
  public repo); only bench lanes and the macOS soak use `wisp`, and no release waits on it. Prove changes locally with the smallest test; never push or rerun just
  to see whether CI passes. When `make ship` reports the queue SATURATED, batch
  commits. A rare `TLS handshake timeout` on a cube runner is usually the home
  WAN, not Longhouse (`control-plane/docs/runbooks/hosted-operations.md`).
- A newer push supersedes a queued CI run (a running one always finishes) and a
  waiting Release run; its release ships your change too. When a release or proof needs
  green CI on an exact SHA whose own run was dropped, `make ci-sha SHA=<full sha>` runs
  full CI for it (a dispatched run on branch `ci-verify/<sha12>`; delete the branch after).
- A red main run ends with an "Attribute main failure" job: the run summary names the
  first failing commit, the last green one, and each suspect commit's author and the
  session that shipped it (`scripts/ci/attribute_main_failure.py`).
- On red main, inspect `git ls-remote --refs origin 'refs/ship-owner/*'`. The
  ref names the repair session and its start time. The author can supply evidence.
  Only the owner fixes forward. Absence of a ref can mean Sauron is still checking.
  Sauron looks for the failed jobs passing on the same commit or a successor.
  A skipped job cannot prove recovery.
- Anchor every CI and deploy claim to an exact SHA, run id and live surface;
  "latest" may belong to another agent.
- Call out schema changes and new required environment variables. For catalog,
  storage or transport changes, prove the deploy on a real user route (machines,
  timeline, detail), not just health.
- Message other sessions only for a real conflict, blocker or handoff.

## Waiting on GitHub

All personal GitHub tokens of the cipher982 account share one 5000/h budget; on
2026-11-15 agent watchers exhausted it and blocked every `gh` call for 15
minutes. Never run `gh run watch` (it polls every 3 s, and several watchers add up
even with `--interval 60`), and never poll GitHub more often than every 45 s.
When you must wait, use `make ship-watch SHA=<sha>` (ETag-cached, 45 s floor);
no `pgrep`/`curl` loops. `gh api rate_limit` is free.

## Reading the result

- Release runs are titled `Release <full sha>`. When the whole range has no runtime changes,
  only Plan runs. Check the summary for the reason. Do not say the canary changed in that case.
- Hosted Live QA is a Release job, run only for sensitive ranges (or by hand with
  `-f qa=true`). Only the schema lane waits for its `passed` verdict.
- `make qa-live` is not a developer command; it refuses personal and dogfood
  targets and needs a canary-control-plane test tenant and a device token for it.
- If the canary deploy fails for an infrastructure reason (paused or ineligible target, host-agent or read timeout),
  the Release job records the evidence in its summary, raises an ops alert, replaces the canary tenant once
  (`scripts/ops/canary_tenant.py heal`) and retries the deploy once; a second failure, or a failure that looks like
  the image's, fails the job. The replacement has a new `release-canary-<stamp>` name (names are never reused);
  every workflow resolves the newest active one itself. Set the repository variable `HOSTED_CANARY_SUBDOMAIN` to it
  afterwards so `make deploy-status` and the ship monitor read the right host. It never applies to david010.
- Rebuilding the canary by hand (normally never needed), with the canary control plane's admin token:
  `canary_tenant.py create --prefix release-canary` (waits until it serves, prints the name), then
  `canary_tenant.py deprovision --subdomain <old>`. The host agent accepts only `release-canary-*` and `rh-*`, and
  the control plane's `app.env` must allow the CI device-token route for those prefixes
  (`CONTROL_PLANE_CI_DEVICE_TOKEN_SUBDOMAINS=release-canary-*,rh-*`).
- Rollback: dogfood never moves backwards or sideways without `rollback=true`, which always takes the QA gate.
  Do not roll back across a forward schema migration without a backup and an owner decision.

## Promoting to user tenants

`gh workflow run promote-user-tenants.yml -f sha=<full sha>` is a dry run (gates and plan);
add `-f dry_run=false` to move tenants (a production run then also moves the control plane's default image for new
signups to the promoted digest), `-f ring=canary` to run the same machinery
over the canary tenant while there are no user tenants. It refuses unless the
exact SHA has green CI, a passed canary deploy and smoke receipt, a passed Hosted Live QA receipt, a passed engine-compat receipt,
a 24 h soak on dogfood (`soak_hours`) and fewer than two real promotion runs in the last
24 h (`max_per_day`). The receipts come from `gh workflow run release.yml -f sha=<sha> -f
qa=true -f engine_compat=true`; the refusal prints the command. It moves tenants two at a
time, checks `/api/health/served` after each, and stops at the first failure. Never
dispatch it for a SHA nobody asked to promote. `make engine-compat` runs the previous-release
check by hand (about a minute on the `ci` VM, `scripts/ops/remote.sh run make engine-compat`).
The gates are in the docstrings of `scripts/ops/release_plan.py` and `scripts/ops/promote_user_tenants.py`; the control plane itself enforces the production soak.

## Moving a surface by hand

Release does this automatically; by hand only to roll back or unstick. State the
full SHA and the commits it sweeps in.

- Release one commit: `gh workflow run release.yml -f sha=<full sha>` (canary
  only); add `-f dogfood=true` to continue to dogfood.
- `make rollback SHA=<full-sha>`. Read RELEASE.md "Rollback" first: do not roll
  dogfood back across a schema migration.
- `make reprovision SUBDOMAIN=<name> IMAGE=ghcr.io/cipher982/longhouse-runtime@sha256:<digest>`
  needs `CONTROL_PLANE_ADMIN_TOKEN` (`control-plane/docs/runbooks/hosted-operations.md`).
  Always pass `SUBDOMAIN` (the fallback is `demo`). Tenant data survives.
- Never deploy a hosted tenant by direct SSH or Compose; it bypasses the
  deployment receipt and target fencing. For tenant logs and state, use the
  read-only `scripts/ops/hosted-session-debug.sh` and the `zerg-hosted-debug` skill.

## CLI release

A CLI release is automatic and nightly: when main's range since the last tag
changed the engine, CLI, runtime daemons, web bundle, desktop app or installer, the
scheduled Cut Release cuts the next patch. Nobody waits on it; David's machines
already follow dogfood. Do not cut one by hand for that. `make release` dispatches `.github/workflows/cut-release.yml` and returns; the
whole release (gates, tag, binaries, notarized DMG, verification, the
"Record released version" commit on main) runs in GitHub Actions. Default
version: next patch after the newest tag; default commit: main's head. Pass
`VERSION=`, `SHA=`, `DRY_RUN=1`, or `WATCH=1` to follow it (once a minute, never
`gh run watch`). Never run the ceremony by hand and never bump manifests on
main: release builds take the version from the tag. A failed Cut Release run
goes to Sauron's ship watch (one rerun, then a release fixer). Report the run
URL and, once green, the release URL. RELEASE.md has the steps and resume rules.
`make launch-readiness SHA=<full-sha>` is the stricter exact-SHA check after the
hosted and release lanes ran; the demo is retired, so pass `ARGS=--skip-demo`.

## iOS: David's phone

"Fixed" means the bug is gone on David's iPhone, so every `ios/` change ends with
`make phone-deploy SHA=<full sha on origin/main>` (default `origin/main`), from any
host. Off a Mac it runs on `cinder`, where the phone is paired; over SSH the login
keychain is locked, so the build runs as a one-shot launchd job in David's GUI
session. A locked phone takes the install and opens the new build next time; that
counts as deployed. Report the SHA and whether it launched. If cinder is asleep or
the phone is unreachable, say so; that is the one case to hand back.

## TestFlight

TestFlight has no users yet. Keep it roughly current (a build after a batch of iOS
work, or when David asks), not on every change. `make testflight` dispatches
`ios-testflight.yml` on a GitHub-hosted Mac (`make help` lists its options; `INTERNAL_ONLY=1`
skips the public group and Beta App Review). Building needs the iOS 26 SDK. `make
testflight-status` shows builds, review state and the public link
https://testflight.apple.com/join/CmEd5kY7 (needs `ASC_API_*`). Public publishing fails
when the group's link differs from the one in
`web/src/features/marketing/landing/links.ts`. Do not ask David to build in Xcode.

Procedure and traps: `ios/scripts/testflight-build.sh --upload` archives unsigned, checks
(`ios/scripts/check-archive.sh`), signs and uploads; the build number is the commit count of the shipped SHA, so the
checkout needs full history. `scripts/ops/testflight.py wait-build` then `publish` (idempotent; beta text and review
details come from `ios/testflight/beta.toml`; `publish --internal-only` skips everything public). The workflow log
is public, so output carries counts only. The build log must show `"revoked_dev_certs": 0`; non-zero means the
unsigned archive path regressed (`testflight.py dev-certs` lists them). Beta App Review is per marketing version;
a build expires after 90 days; sign-in is our own account service in a system web sheet (Guideline 4.8 risk: if
rejected, add Sign in with Apple, not a workaround).

## Local dogfood refresh

A machine with `make dogfood-autorefresh` on (a LaunchAgent on macOS, a systemd
user timer on Linux) follows the commit dogfood serves by itself, checking every
minute; `make dogfood-autorefresh STATUS=1` shows its last attempt. Without it, a
hosted ship does not update the machine: after a ship that changed the CLI,
engine, Desktop App, installer or hooks, run `make dogfood-refresh` (`make help`
lists `SHA`, `HERE`, `FORCE`). It runs detached and kept awake, so a
dropped SSH session only stops the log you follow. Then confirm the machine still ships
(`longhouse-server sessions list --limit 1` shows fresh activity). Skip it for
web-only, docs-only, test-only and hosted-runtime-only changes.

## Report

Give the task SHA, runtime disposition (`deployed`, `canary_only`, `no_runtime_change` or `unverified`), the
Release run URL, the Hosted Live QA verdict (or "skipped"/"pending"/"failed"), the
commit dogfood serves (its `/api/health` build commit), and which local refresh,
release or device install was needed. There is no production deploy. If nothing
deployed, do not say the canary changed.
