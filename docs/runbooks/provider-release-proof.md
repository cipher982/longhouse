# Provider Release Proof Runbook

Generate, compare, accept, and inspect provider proof artifacts. Each Make
target's help line (`make help`) and each script's `--help` give the full flags;
this page keeps the rules they do not state.

## Rules

- Pass provider binaries explicitly. The harness does not search ambient PATH.
  Do not pass `$(command -v ...)` unless the installed artifact is deliberately
  the subject of a manual diagnostic run. Scenarios that do not execute a
  provider still receive the explicit build mapping, so a later scenario change
  cannot silently switch to an installed laptop binary.
- Use generated fakes for hermetic CI and exact staged artifacts for upstream
  release proof.
- Keep live-token profiles opt-in (`--include-live-token-streaming`). They may
  spend provider tokens.
- Run every step that executes a real provider binary (the single-binary proof,
  the old/new differential, the installed-provider smoke) on a disposable host
  (a scratch VM or the bench), never on a machine whose Machine Agent ships your
  own history: a provider writes its state to its own directories, and that
  agent imports them.
- Treat execution status, assertion outcome, operational policy, and human
  assessment as separate facts.
- Accept only green, complete, identity-bound proof artifacts. Accepted
  artifacts are immutable evidence: reaccept a scenario only after reviewing the
  new raw proof and understanding every changed assertion.
- Never promote evidence across provider version, executable identity,
  Longhouse SHA, scenario revision, oracle digest, platform, or architecture.

## Commands

| Goal | Command |
|---|---|
| Hermetic all-provider smoke (generated fakes, artifact-local build store) | `make provider-release-proof-universal-smoke ARTIFACT=... EVIDENCE_ROOT=...` |
| One explicit provider binary | `make provider-release-proof PROVIDER=... PROVIDER_BIN=/abs/path ARTIFACT=... EVIDENCE_ROOT=...` (attach universal scenarios with `scripts/qa/provider-release-proof.py --run-universal-harness --universal-scenario ...`) |
| Universal harness directly | `scripts/qa/universal-agent-harness.py --provider ... --provider-bin ... --scenario ...`; with several providers every `--provider-bin` is `name=/abs/path` |
| Real installed-provider smoke | `scripts/qa/provider-release-proof-universal-smoke.py --use-real-provider-bins ...` |
| Old/new differential | `make provider-release-proof-staged-old-new PROVIDER=... OLD_PROVIDER_BIN=... NEW_PROVIDER_BIN=... OLD_PROVIDER_VERSION=... NEW_PROVIDER_VERSION=...` |
| Accept a green artifact / compare a new one | `make provider-release-proof-accept PROOF=...` / `make provider-release-proof-diff CANDIDATE=...` (default `BASELINE_ROOT=.provider-release-proofs`) |

Smoke results: yellow is valid when the artifact contains only typed
unsupported operations or stronger-evidence gaps; red means the harness,
projection, build identity or an executable scenario regressed. The real
installed-provider smoke is the one entry point allowed to resolve PATH: it
resolves each provider once, records `provider_bin_sources`, and stops before
the harness if any requested provider is missing, so it never produces a
partially real proof. In an old/new differential, a shared infrastructure
failure is not a compatibility pass, and a difference is actionable only when
the compared identities and scenario inputs match.

## Reading results

Start with `execution_status` (did the runner complete), then the provider and
Longhouse identities (was the intended subject tested), coverage completeness,
assertion outcomes, raw references, and the old/new diff. Common setup failures:
`provider_binary_not_found` (no explicit build supplied),
`provider_binary_version_mismatch`, `provider_release_proof_prerequisites_missing`,
`baseline_missing`, `insufficient_coverage` (completed without every required
assertion), `provider_release_proof_drift` (comparable artifacts disagree).

Rules that hold for any provider proof:

- A runner failure is not provider incompatibility, a model explanation cannot
  create a passing assertion, and a baseline comparison cannot turn missing
  evidence into proof.
- Every provider binary path is explicit. An omitted build fails as
  `undeclared_provider_build`; a missing path as `provider_binary_not_found`. The
  harness never searches the ambient `PATH`.
- Hermetic fakes prove Longhouse behavior, not that the current upstream provider
  still behaves the same way.
- Cursor releases are forward-only: builds can be observed, never requested by
  version.
- An entrypoint digest misses npm payload trees, sibling assets, symlink targets,
  interpreters, plugins and self-updated files; build identity needs the whole
  install closure.

Validation: `make validate-provider-cli-canaries`, then `make test`.
