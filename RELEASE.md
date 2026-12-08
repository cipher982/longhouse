# Releasing Longhouse

A release is how installed users and self-hosters get new code: installed CLIs,
the macOS app, and self-hosted Runtime Hosts only change when a `vX.Y.Z` release
ships. A green push to `main` does not do that. The Release workflow
(`.github/workflows/release.yml`) builds the runtime image, qualifies it on the
hosted canary and deploys personal dogfood by itself (no tag or release
needed). The `zerg-ship` skill has those commands and gates. The iOS app ships
separately to TestFlight with `make testflight`.

## Tags

| Tag | Workflow | Ships |
|---|---|---|
| `vX.Y.Z` | `cut-release.yml`, which dispatches `release-wheel.yml`, `local-runtime-release.yml`, then (after the GitHub release is published) `publish.yml`, and Launch Gate's install check | PyPI wheel, `longhouse` and `longhouse-engine` binaries, signed macOS DMG |

`vX.Y.Z` is what ships to users. The tag is the release version: main's
manifests are not bumped before a release.

## Cutting a `vX.Y.Z` release

```bash
make release                      # next patch after the newest vX.Y.Z tag, at main's head
make release VERSION=vX.Y.Z SHA=<full main sha>
make release DRY_RUN=1            # every step except the tag, the release, the publish runs and the push
make release WATCH=1              # follow it once a minute until it ends (or: make release-watch RUN=<id>)
```

Usually nobody runs this: a green Release on main that changed what ships
starts Cut Release by itself (below). `make release` dispatches the Cut Release workflow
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
   its cover).
3. **Tag and release.** Pushes the tag, creates the GitHub release as a
   draft, and dispatches `release-wheel.yml` (the `longhouse` wheel) and
   `local-runtime-release.yml` (engine and CLI binaries, signed and notarized
   DMG; notarization runs on `wisp`) on the tag. Both attach their assets to
   the draft. The last job, `sign-checksums`, checks every binary against
   `local-runtime-checksums.txt` and signs it with the release key
   (`local-runtime-checksums.txt.sig`). It waits for both.
4. **Verify and publish.** Every expected asset is on the release, the
   checksums signature verifies against `config/release-signing-public-key.pem`
   and both notarization fields read `notarized`; only then is the draft
   published, and only after that does `publish.yml` upload the release's own
   wheel to PyPI (it refuses a draft). Uploading earlier left v0.1.96 on PyPI
   with no published GitHub release; in this order a failure leaves GitHub
   ahead of PyPI, and a rerun of the PyPI step completes it. Releases are immutable once published (repository setting), so
   no asset or tag changes after this. Then Launch Gate and
   `verify-release-install.yml` install the published release (and upgrade to
   it from the previous one) on Linux and `wisp`; then launch readiness of the
   published release (PyPI package and runtime artifacts carry this version and
   commit).
5. **Record the version.** Pushes "Record released version X.Y.Z" to main,
   replaying it when another push wins the race, so development builds, the
   hosted runtime and the iOS app report the released version.

**Release signature.** The installer, the engine's self-update and the wheel's
runtime-artifact fetcher trust a release's checksums only with a valid ECDSA
P-256 signature from the release key, whose public half each of them pins
(canonical copy `config/release-signing-public-key.pem`). The key signs the
line `longhouse release vX.Y.Z` and then the checksums, so a signature is valid
for its own tag only: one release's manifest and signature attached to another
tag are refused. `sign-checksums` signs only after every binary in the manifest
carries that tag's build-provenance attestation from `local-runtime-release.yml`. The private key is
the `RELEASE_SIGNING_KEY` secret of the `release-signing` environment (`v*` tags
only), read only by `sign-checksums` on a GitHub-hosted runner; its backup is
Infisical `ops-infra/prod` `LONGHOUSE_RELEASE_SIGNING_KEY`. To rotate it, change
all four pinned copies (`scripts/tests/release-signing-key.test.py`) and the
secret together; releases signed by the old key stop installing.

One release runs at a time (a concurrency group, never cancelled). Rerunning a
failed run, or dispatching again with the same `VERSION`, finishes that release:
an existing tag at the same commit, the release and any publish run are reused,
never duplicated. A tag never moves.

**Version stamping.** Release builds take their version from the tag:
`generate_build_identity.py` reads it from the tag ref, and
`scripts/build/stamp_release_version.py` writes it into `server/pyproject.toml`,
`engine/Cargo.toml`, both lockfiles and `Version.xcconfig` in the build's own
checkout, after the identity, so the identity stays clean. The tagged commit's
own manifests hold the previous release's version.

**Automatic releases** are nightly: a scheduled Cut Release (08:17 UTC)
releases main's head as the next patch when its range since the last tag
changed what a CLI release ships (`RELEASE_INPUTS` in `cut_release.py`;
"Record released version" commits do not count) and no tag already points at
it. Otherwise the run ends after Plan, green. Nobody waits on it: dogfood
deploys on every push and David's machines follow dogfood
(`make dogfood-autorefresh`). To turn it off, comment out the `schedule:` block
in `cut-release.yml`.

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

A release is cut as a GitHub **prerelease** and promoted after a soak
(`promote-machine-release.yml`, hourly: 24 h installable, the candidate's engine
passed against the oldest server still serving users, the candidate machines
healthy). Until then `releases/latest`, the installer and every stable Machine Agent
keep the previous release. `"channel": "candidate"` in `update-control.json` makes
a machine take the newest release, prerelease included, at its next check.

A release-build Machine Agent updates itself (default policy `apply`): it checks
every 6 hours, installs the latest release, and restarts only when no session is
mid-turn. Opt out with `~/.longhouse/agent/update-control.json`
(`{"policy": "notify"}` or `"off"`; `"pin_version": "0.1.90"` holds or rolls back to an
exact release; `longhouse-engine update rollback <version>` reinstalls a staged
one). Machines with `Longhouse.app` installed are not self-updated; the web
Machines page shows the installer command for them.

For the desktop app, download the DMG from the release and drag-install.

## Signing and notarization

Stable tags (`^v[0-9]+\.[0-9]+\.[0-9]+$`) require signing and notarization.
Other tags get ad-hoc signing and no notarization (smoke tests only). A stable
tag never falls back to ad-hoc: if a required GitHub secret is missing the
signing step fails fast. The secrets are `MACOS_SIGNING_CERT_P12_BASE64`,
`MACOS_SIGNING_CERT_PASSWORD`, `MACOS_SIGNING_IDENTITY`, `MACOS_NOTARY_APPLE_ID`,
`MACOS_NOTARY_APP_PASSWORD` and `MACOS_NOTARY_TEAM_ID`.

## Runtime image

The runtime image is built on a `main` push that touches runtime paths
(`server/`, `web/`, `engine/`, `config/`, the runtime Dockerfile; the
`runtime_image` list in `.github/path-filters.yml`) once CI is green, and tagged
with the commit SHA. The Release workflow's archive job copies the image to the
immutable object store and moves `:latest` to it if it is still main's head.
Hosted tenants always get the digest-pinned image through a deployment, never
`:latest`.

## Rollback

- **PyPI:** wheels are immutable. Publish a new `vX.Y.Z+1` with the previous commit's content.
- **Desktop app:** replace the DMG on the old release, or cut a new release at the previous commit.
- **Hosted runtime (canary and dogfood):** there is no automatic rollback. A red
  Release leaves dogfood on the last good image (dogfood is deployed last, after
  the canary and, for sensitive ranges, QA). To go back on purpose, run
  `make rollback SHA=<previous full sha>`: it runs Release for that commit with
  `rollback=true`, reusing its image, through the canary and QA gate. Each
  image also has an immutable OCI copy in the object store
  (`scripts/ops/release-artifacts.py fetch`) if GHCR no longer has it. **Check
  schema first:** `scripts/ops/runtime-schema.py` and the image's
  `org.longhouse.catalog-schema.*` labels say what each image reads. Rolling
  back across a forward migration can leave a tenant on an image that cannot
  read its own data; david010 holds irreplaceable history, so do not roll back
  across a schema change without a backup and a decision from the owner.
- **Production (longhouse.ai):** dark, no deploy target. One is added to
  `release.yml` when it launches.
