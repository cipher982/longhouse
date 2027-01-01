# Releasing Longhouse

## What moves after a push to main?

| Destination | Trigger | How to check |
|---|---|---|
| Hosted web app and API | Release compares the served commit with the target. A change to the image can restart the server even if the web bundle is unchanged. | Read the Release summary for matching files. Run `make deploy-status` for live commits. |
| Hosted customers, and the image a new signup starts on | Deploy Customers, nightly: their server moves to the newest commit that has run on dogfood and passed its checks. | Read the workflow summary; it says why each newer commit was passed over. |
| Development machines | With `make dogfood-autorefresh` enabled, the timer follows the newest main commit that passed CI and has the same server as the served one, and rebuilds when local inputs changed. An engine-only change therefore arrives within minutes of its CI passing; a change that also touches the server arrives once the server runs it. | Run `make dogfood-autorefresh STATUS=1` on the machine. The last handled commit can be newer than the last install. |
| CLI binaries, runtime daemons and macOS app | Cut Release checks for package changes nightly. It goes live as soon as it is built, signed and verified; the installer and Machine Agents follow it. | Check the release tag and the machine’s `longhouse build-identity`. |
| iOS | `make ios-ship` publishes a main revision to the internal TestFlight group. `make testflight` also publishes it to the public beta. | `make ios-status` says whether a commit is tested, available, installed and running; `make testflight-status` lists builds and groups. |
| Public site | `make public-site` publishes the static pages separately. | Check the published pages. |

## Tracking a hosted change

`make ship SHA=<commit>` lands it and `make ship-watch SHA=<commit>` waits for the
result. Then check `make deploy-status` and the target's `/api/health/served`.
The website, iOS and packages ship separately, as in the table above.

## Tags

| Tag | Workflow | Ships |
|---|---|---|
| `vX.Y.Z` | `cut-release.yml`, which dispatches `local-runtime-release.yml` and Launch Gate's install check | `longhouse` and `longhouse-engine` binaries, runtime daemons, signed macOS DMG |

`vX.Y.Z` is what ships to users. The tag is the release version: main's
manifests are not bumped before a release.

## Cutting a `vX.Y.Z` release

```bash
make release                      # next patch after the newest vX.Y.Z tag, at main's head
make release VERSION=vX.Y.Z SHA=<full main sha>
make release DRY_RUN=1            # every step except the tag, the release, the publish runs and the push
make release WATCH=1              # follow it once a minute until it ends (or: make release-watch RUN=<id>)
```

Usually nobody runs this: a nightly Cut Release (08:17 UTC) releases main
when it changed what ships (below). `make release` dispatches the Cut Release workflow
(`.github/workflows/cut-release.yml`) and returns. The release runs in GitHub
Actions from start to finish; nothing runs on a laptop. It is shipped when the
run is green; anything short of that is a failed release, not a partial one.
A failed run reaches Sauron's `longhouse-ship-watch`, which reruns its failed
jobs once and then hands it to a release fixer session.

What the run does (steps and reasons in `scripts/ops/cut_release.py`):

1. **Plan.** The version (default: next patch after the newest tag) and the
   commit (default: main's head, skipping "Record released version" commits,
   which have no CI). It refuses a commit that is not on main, adds nothing to
   the last release, or predates build-time version stamping.
2. **Gates.** Pins the commit as branch `cut-release/vX.Y.Z`, dispatches Launch
   Gate on it when the commit has no run of its own, and CI on it when the
   commit has no green or running CI (a run on that branch is in its own
   concurrency group, so no main push can cancel it), then waits for `CI`,
   `Release`, `Launch Gate` and the canary for that exact commit
   (`scripts/ops/launch-readiness.py --accept-covering`: on a busy main a
   cancelled run counts when a descendant's run covers it, an uncovered one is
   rerun at most twice, and a skipped Release behind a superseded CI waits for
   its cover). None of these needs a GitHub-hosted Mac: GitHub sometimes has none
   for hours.
3. **Tag and release.** Pushes the tag, creates the GitHub release as a
   draft, and dispatches `local-runtime-release.yml` (engine and CLI binaries,
   runtime daemons and archive, signed and notarized DMG) on the tag. Every job
   runs on a GitHub-hosted machine, never on the self-hosted lanes, which run
   third-party packages. Each build attests its files and attaches them to the
   draft. The last job, `sign-checksums`, checks that every attached file has
   that attestation, writes `local-runtime-checksums.txt` and signs it with the
   release key (`local-runtime-checksums.txt.sig`).
4. **Verify and publish.** Every expected asset is on the release, the
   checksums signature verifies against `config/release-signing-public-key.pem`
   and both notarization fields read `notarized`; only then is the draft
   published, as the latest release. It is live from here: new installs get it,
   and Machine Agents update to it. Releases are immutable once published
   (repository setting), so no asset or tag changes after this.
5. **Record the version.** Pushes "Record released version X.Y.Z" to main,
   replaying it when another push wins the race, so development builds, the
   hosted runtime and the iOS app report the released version.
6. **Check the live release.** Launch Gate and `verify-release-install.yml`
   install it on Linux and a hosted Mac, `verify-machine-upgrade.yml` takes the
   previous release through its own self-update to it, and
   `verify-engine-compat.yml` runs its engine against the oldest server still
   serving users. The Mac checks wait up to 6 hours for GitHub to have a Mac.
   Then launch readiness (runtime artifacts carry this version and commit). A
   failure here means the live release is bad or a check is flaky: read it, then
   roll back or fix forward ("Rollback").

**Release signature.** The installer and the engine's self-update trust a
release's checksums only with a valid ECDSA P-256 signature from the release
key, whose public half each of them pins (canonical copy
`config/release-signing-public-key.pem`). The key signs the
line `longhouse release vX.Y.Z` and then the checksums, so a signature is valid
for its own tag only: one release's manifest and signature attached to another
tag are refused. `sign-checksums` signs only after every attached file carries that tag's
build-provenance attestation from `local-runtime-release.yml` on a GitHub-hosted runner. The private key is
the `RELEASE_SIGNING_KEY` secret of the `release-signing` environment (`v*` tags
only), read only by `sign-checksums` on a GitHub-hosted runner; its backup is
Infisical `ops-infra/prod` `LONGHOUSE_RELEASE_SIGNING_KEY`. To rotate it, change
both pinned copies (`scripts/tests/release-signing-key.test.py`) and the
secret together; releases signed by the old key stop installing.

One release runs at a time (a concurrency group, never cancelled). Rerunning a
failed run, or dispatching again with the same `VERSION`, finishes that release:
an existing tag at the same commit, the release and any publish run are reused,
never duplicated. A tag never moves.

**Version stamping.** Release builds take their version from the tag:
`generate_build_identity.py` reads it from the tag ref, and
`scripts/build/stamp_release_version.py` writes it into `server/pyproject.toml`,
its lockfile and `Version.xcconfig` in the build's own
checkout, after the identity, so the identity stays clean. The tagged commit's
own manifests hold the previous release's version. `engine/Cargo.toml` stays at 0.0.0: the engine
reads its version from the build identity.

**Automatic releases** are nightly: a scheduled Cut Release (08:17 UTC)
releases main's head as the next patch when its range since the last tag
changed what a CLI release ships (`is_release_input` in `cut_release.py`,
"Record released version" commits do not count) and no tag already points at
it. Otherwise the workflow ends after Plan. To disable nightly releases, remove the schedule in `cut-release.yml`.

## Verify an install

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
longhouse verify-pair
longhouse local-health --json
```

`get.longhouse.ai/install.sh` serves the script from the latest published
release tag, not `main` (the control plane resolves the tag from GitHub's
`releases/latest`), so a new machine gets the last release's installer and the
binaries it installs. To install from `main` or an older tag, ask the control
plane directly: `curl -fsSL 'https://control.longhouse.ai/install.sh?ref=main' | bash`
(`ref` is `main` or a tag such as `v0.1.94`; `get.longhouse.ai` drops the query).

A release-build Machine Agent updates itself (default policy `apply`): it checks
every 15 minutes, installs the latest release, and restarts only when no session is
mid-turn. Opt out with `~/.longhouse/agent/update-control.json`
(`{"policy": "notify"}` or `"off"`; `"pin_version": "0.1.90"` holds or rolls back to an
exact release; `longhouse-engine update rollback <version>` reinstalls a staged
one). `Longhouse.app` follows the Machine Agent: when a newer release is running,
it installs that release of itself and starts again, once none of its windows is
open (`AppUpdate.swift`).

## Signing and notarization

Stable tags (`^v[0-9]+\.[0-9]+\.[0-9]+$`) require signing and notarization.
Other tags get ad-hoc signing and no notarization (smoke tests only). A stable
tag never falls back to ad-hoc: if a required GitHub secret is missing the
signing step fails fast. The secrets are `MACOS_SIGNING_CERT_P12_BASE64`,
`MACOS_SIGNING_CERT_PASSWORD`, `MACOS_SIGNING_IDENTITY`, `MACOS_NOTARY_APPLE_ID`,
`MACOS_NOTARY_APP_PASSWORD` and `MACOS_NOTARY_TEAM_ID`.

## Runtime image

Release checks the whole range since dogfood’s served commit. A push can carry
a web change from an earlier commit even when the newest commit only edits tests.
The `runtime_image` filter in `.github/path-filters.yml` selects candidates.
`scripts/ops/release_plan.py` removes excluded server trees, nonproduction web
files and engine files outside the normalizer. The summary lists up to 20
matching paths. The Decide log contains the full list.

The fast path queues dogfood once the image is ready. CI and canary checks
run in parallel. The control plane normally spaces successful deployment starts
by at least 15 minutes. Schema changes also wait for green CI, canary and
applicable QA checks, and the schema window. A successful canary can therefore
serve a newer commit than dogfood.

The workflow tags images with the commit SHA and moves `:latest` only if the
commit is still the head of main. Hosted deployments use a pinned digest.

## Rollback

- **CLI release:** `gh release edit <previous vX.Y.Z> --latest` gives new
  installs the previous release at once. Machines that already updated stay on
  the bad one, so cut the fix as the next patch (`make release`).
- **Desktop app:** replace the DMG on the old release, or cut a new release at the previous commit.
- **Hosted runtime (canary and dogfood)**. The control plane puts the old image
  back when any tenant on the server does not serve on the new one. Later CI or QA failures can leave a fast deployment live.
  To roll back manually, run
  `make rollback SHA=<previous full sha>`: it runs Release for that commit with
  `rollback=true`, reusing its image, through the canary and QA gate. Rollback
  is by GHCR digest only: an image GHCR no longer has must be rebuilt from its
  commit. **Check
  schema first:** `scripts/ops/runtime-schema.py` and the image's
  `org.longhouse.catalog-schema.*` labels say what each image reads. Rolling
  back across a forward migration can leave the server on an image that cannot
  read its own data; david010 holds irreplaceable history, so do not roll back
  across a schema change without a backup and a decision from the owner.
- **Hosted customers:** `make deploy-server SERVER=customers IMAGE=<previous image@digest>
  SHA=<its commit> REASON="..." ARGS=--rollback`, with the production control
  plane's `CONTROL_PLANE_URL` and `CONTROL_PLANE_ADMIN_TOKEN`. The same schema rule
  applies. `gh workflow disable deploy-customers.yml` keeps the next night from
  moving them forward again.
