---
name: zerg-ship
description: Land and ship a Longhouse change (the `cowbell` flow) - push an exact SHA, watch the Release workflow, read Hosted Live QA, install an iOS change on David's iPhone, decide whether a CLI release or local dogfood refresh is also needed. Use when pushing to main, answering "is it deployed", main is red, rolling back, or promoting or releasing by hand.
---

# Ship a change

What a host runs now: `make deploy-status`, or `build.commit` in its `/api/health`.
Release gates and lanes are decided by `scripts/ops/release_plan.py`; the CLI release
procedure is [RELEASE.md](../../../RELEASE.md).

## What a change needs

| Change touches | What ships it |
|---|---|
| `server/`, `web/`, `engine/`, `config/`, runtime Dockerfile | The push. Release deploys the `canary` server and David's `dogfood` server. |
| CLI, hooks, installer, engine, Desktop App | Development machines follow dogfood (`make dogfood-autorefresh STATUS=1`), or `make dogfood-refresh`. Packages come from the nightly Cut Release. |
| `ios/`, including the generated `transcript.html` | `make phone-deploy SHA=<full sha>` after landing |
| Public site | `make public-site` |
| Control plane | `~/git/zerg/control-plane` README |

A commit that spans rows needs each one done and verified. Customers move
only through Deploy Customers, nightly (below).

## Land (`cowbell`)

1. Work in a worktree:
   `git -C ~/git/zerg/longhouse worktree add ~/git/_wt/longhouse-<name> -b <name> origin/main`,
   with `touch .wt-keep` while it is live. Commit explicit paths. Remove the worktree and
   branch after landing.
2. Run the focused tests (`zerg-testing`).
3. `make ship SHA=<full-sha> ARGS="--branch main"`. Without `--branch main` a topic
   worktree pushes its own branch and nothing deploys. Exit 0 means the push stood, not
   that CI passed. Exit 4 is a failed precheck, exit 5 a real conflict with nothing pushed.
   If main moved, `ship` replays your commit, so report the SHA it prints.
4. Asked to land: report the SHA and stop; Sauron owns main after the push. Asked to go
   live: `make ship-watch SHA=<full-sha>`, then check the served commit and the feature
   itself. A green workflow can skip a deployment.

Never hand-build a `git push` chain, and never pipe a gate into `tail` or `grep` before `&&`.

**Schema changes.** `make ship` prints `SCHEMA CHANGE`; tell David. Dogfood takes these only
in its quiet window (`DOGFOOD_SCHEMA_WINDOW`), and later commits wait behind them. Deploying
one now stops his tenant, so do it only when he asks in that session:
`gh workflow run release.yml -f sha=<sha> -f dogfood=true -f schema_now=true -f schema_now_confirm=<today's UTC date, YYYY-MM-DD>`.

## Shared checkout and CI

- Never run a `--fix` linter over a directory: it deletes pytest fixtures it thinks are
  unused. `rustfmt <file>` follows `mod` declarations, so check `git status` after it.
- Never push or rerun just to see whether CI passes. When `make ship` reports the queue
  SATURATED, batch commits.
- A newer push replaces a queued CI or Release run and ships your change too. For green CI
  on an exact SHA whose run was dropped: `make ci-sha SHA=<full sha>`, then delete its
  `ci-verify/<sha12>` branch.
- Red main: the "Attribute main failure" job names the suspect commit, and
  `git ls-remote --refs origin 'refs/ship-owner/*'` names the session repairing it. Only
  that session fixes forward.
- Code the hosted normalizer runs belongs in `engine/src/normalize/` or
  `engine/src/pipeline/`. If the image build asks for another module, move the code there
  rather than adding the module to the list.

## Waiting on GitHub

Every agent shares one GitHub request budget, and watchers have exhausted it. Use
`make ship-watch`; never `gh run watch`, and never poll faster than every 45 s.

## Reading the result

- If the range has no runtime changes, only Plan runs. Do not say the canary changed.
- Hosted Live QA runs only for sensitive ranges, or with `-f qa=true`.
- For catalog, storage or transport changes, check a real user route (machines, timeline,
  detail), not just health.

## iOS

David's iPhone is the only phone that matters until Longhouse has users. An `ios/` change is
shipped when it is installed there, so every one ends with
`make phone-deploy SHA=<full sha on main>`, from any host. It builds on the Mac the phone is
paired with and installs directly; nobody opens Xcode or TestFlight. The app restarts. A
locked phone takes the install and runs it the next time the app is opened.

Start the report with "On your iPhone" or "Not on your iPhone", then the SHA. If the Mac is
asleep or the phone is unreachable, say that, and offer the same command again or an internal
TestFlight build (`make testflight INTERNAL_ONLY=1 SHA=<full sha>`). A TestFlight build being
available is not the change being on the phone: David still has to install it.

TestFlight is for testers: ship it only when David asks. Without `INTERNAL_ONLY=1` it goes to
the public beta.
Apple reviews one public build at a time: a 422 "already in beta review" means the upload
worked and the internal group has it. Signing and build-number traps are in the header of
`ios/scripts/testflight-build.sh`; tester text is in `ios/testflight/beta.toml`.

## By hand

State the full SHA and the commits it sweeps in.

- Release one commit: `gh workflow run release.yml -f sha=<full sha>` (canary only); add
  `-f dogfood=true` to continue to dogfood.
- Roll back: `make rollback SHA=<full-sha>`. Never across a schema migration without a
  backup and David's decision (RELEASE.md, "Rollback").
- Move a server to an image: `make deploy-server SERVER=canary|dogfood|customers IMAGE=<image@digest>
  SHA=<its commit> REASON="..."` (`ARGS=--rollback` to go back). A deployment moves a whole server;
  no tenant has an image of its own. Never deploy over SSH or Compose.
- Customers: `deploy-customers.yml` moves them every night to the newest commit that has run on
  dogfood for a day and passed its checks. By hand it is a dry run unless `-f dry_run=false`;
  `-f sha=<full sha>` names one commit, only when David asked for it. The summary says why a commit
  was passed over.
- CLI release: automatic and nightly. `make release` cuts one by hand; never bump manifests
  on main.

## Report

The landed SHA, what was deployed (or that nothing was), the Release run URL, the QA verdict
if it ran, whether an iOS change is on David's iPhone, and any local refresh or package that was needed.
