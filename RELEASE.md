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
| `vX.Y.Z` | `publish.yml` and `local-runtime-release.yml`, on the GitHub release | PyPI wheel, `longhouse` and `longhouse-engine` binaries, signed macOS DMG |

`vX.Y.Z` is what ships to users.

## Cutting a `vX.Y.Z` release

```bash
make release VERSION=vX.Y.Z
```

That is the whole procedure. `scripts/ops/release.sh` runs end to end and fails
the release instead of leaving a gap to find later, so there are no manual
verification steps after it. It is shipped when the script prints
`Release vX.Y.Z shipped and verified.`; anything short of that is a failed
release, not a partial one.

Run it from any checkout, on any branch, clean or not. It takes the `release`
ring lock (`scripts/ops/ring_lock.py`; a second release is refused and told who
holds it, and the lock frees itself if the holder dies). It then makes a
disposable worktree of the exact `origin/main` commit under `/tmp/agents`, runs
every step there, and removes it on exit. A release therefore never sweeps
another checkout's unpushed work into the tag.

What it does, in order (each step's details and reasons are in the script):
bump every manifest in `.bumpversion.toml`; commit and run `make test-ci` on that
exact commit under the heavy-build lock (do not wrap `make release` in your own
`lockf`); push the candidate to `main` by exact SHA; wait on `CI`, `Release` and
`Launch Gate` for that SHA plus a matching build on the canary
(`scripts/ops/launch-readiness.py --skip-demo`); `gh release create`, which fires
`publish.yml` (PyPI wheel) and `local-runtime-release.yml` (engine and CLI
binaries, signed and notarized DMG); then verify the release assets and that
both notarization fields read `notarized`. A failed release is safe to rerun
with the same `VERSION`: the script resumes from the unpushed bump kept at
`refs/longhouse/release-candidates/<version>` and skips a validation that
already passed (`RELEASE_REVALIDATE=1` forces it). It refuses when the tag
already exists.

## Verify an install

```bash
curl -fsSL https://get.longhouse.ai/install.sh | bash
longhouse verify-pair
longhouse local-health --json
```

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
