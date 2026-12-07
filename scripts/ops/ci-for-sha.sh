#!/usr/bin/env bash
# Run the full CI workflow on an exact main commit whose own push run was dropped (a newer push replaced it while
# it queued), so a release or proof that needs "green CI on this exact SHA" has one. Costs a full CI run (every
# lane, workflow_dispatch runs them all): use it for a SHA you are about to release or prove, not routinely.
#
#   ci-for-sha.sh <full-sha>     push branch ci-verify/<sha12> at the SHA, dispatch CI on it, print how to follow it
#
# Release's CI-green check (scripts/ops/release_plan.py ci_green) reads CI runs by head_sha, so the dispatched run
# counts. Delete the branch afterwards: git push origin --delete ci-verify/<sha12>
set -euo pipefail
SHA="${1:?usage: ci-for-sha.sh <full-sha>}"
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SHA="$(git -C "$ROOT" rev-parse --verify "${SHA}^{commit}")"
git -C "$ROOT" fetch --quiet origin main
git -C "$ROOT" merge-base --is-ancestor "$SHA" refs/remotes/origin/main || { echo "ci-for-sha: $SHA is not on origin/main" >&2; exit 1; }
if gh api "repos/{owner}/{repo}/actions/workflows/contract-first-ci.yml/runs?head_sha=${SHA}&status=success&per_page=20" --jq '[.workflow_runs[]|select(.event=="push" or .event=="workflow_dispatch")]|length' | grep -qv '^0$'; then
  echo "ci-for-sha: ${SHA:0:12} already has a green CI run; nothing to do."
  exit 0
fi
BRANCH="ci-verify/${SHA:0:12}"
git -C "$ROOT" push --quiet origin "${SHA}:refs/heads/${BRANCH}"
gh workflow run contract-first-ci.yml --ref "$BRANCH"
echo "ci-for-sha: dispatched CI for ${SHA:0:12} on ${BRANCH}."
echo "  follow: gh run list --workflow contract-first-ci.yml --branch ${BRANCH}   (ship-watch follows main, not this run)"
echo "  then:   git push origin --delete ${BRANCH}"
