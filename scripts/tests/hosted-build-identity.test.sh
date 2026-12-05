#!/usr/bin/env bash
# The deploy helper reads the image's build identity from its registry config label and pulls the image to read
# the file only when the label is absent. A reader failure (a digest mismatch, a malformed label) refuses the
# deployment instead of falling back. The registry reader itself is covered by image-build-identity.test.py.
set -euo pipefail

SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
ROOT_DIR="$(cd "$SCRIPT_DIR/.." && pwd)"

# shellcheck disable=SC1091
source "$ROOT_DIR/lib/hosted-instance.sh"

scratch="$(mktemp -d)"
trap 'rm -rf "$scratch"' EXIT

# A fake docker on PATH records every call; `run` prints the file a full pull would have read.
mkdir -p "$scratch/bin"
cat >"$scratch/bin/docker" <<'SH'
#!/usr/bin/env bash
printf '%s\n' "$*" >>"$FAKE_DOCKER_LOG"
if [[ "$1" == "run" ]]; then
  printf '{\n  "commit": "from-the-image-filesystem"\n}\n'
fi
SH
chmod +x "$scratch/bin/docker"
export PATH="$scratch/bin:$PATH"
export FAKE_DOCKER_LOG="$scratch/docker.log"
unset REGISTRY_USERNAME REGISTRY_PASSWORD

image="ghcr.io/cipher982/longhouse-runtime@sha256:$(printf 'a%.0s' {1..64})"
label_identity=$'{\n  "commit": "from-the-label"\n}\n'
LABEL_EXIT=0

_lh_hosted_read_build_identity_label() {
  [[ "$1" == "$image" ]] || { echo "label reader got $1" >&2; return 1; }
  if (( LABEL_EXIT == 0 )); then
    printf '%s' "$label_identity"
  fi
  return "$LABEL_EXIT"
}

resolve() {
  unset LH_DEPLOYMENT_BUILD_IDENTITY
  : >"$FAKE_DOCKER_LOG"
  _lh_hosted_resolve_build_identity "$image" 2>"$scratch/stderr"
}

# Label present: the identity comes from the label, the trailing newline dropped as before, and docker never runs.
LABEL_EXIT=0
resolve
[[ "$LH_DEPLOYMENT_BUILD_IDENTITY" == $'{\n  "commit": "from-the-label"\n}' ]] || {
  echo "Expected the label's identity, got: $LH_DEPLOYMENT_BUILD_IDENTITY" >&2; exit 1; }
[[ ! -s "$FAKE_DOCKER_LOG" ]] || { echo "Expected no docker call with a label:" >&2; cat "$FAKE_DOCKER_LOG" >&2; exit 1; }

# Label absent (exit 3): log the fallback and read the file from the pulled image.
LABEL_EXIT=3
resolve
[[ "$LH_DEPLOYMENT_BUILD_IDENTITY" == $'{\n  "commit": "from-the-image-filesystem"\n}' ]] || {
  echo "Expected the fallback identity, got: $LH_DEPLOYMENT_BUILD_IDENTITY" >&2; exit 1; }
grep -q -- "--pull=always" "$FAKE_DOCKER_LOG" || { echo "Expected the fallback to pull and run the image" >&2; exit 1; }
grep -q "/app/zerg/build_identity.json" "$FAKE_DOCKER_LOG" || { echo "Expected the fallback to read the staged file" >&2; exit 1; }
grep -q "no build identity label" "$scratch/stderr" || { echo "Expected the fallback to be logged" >&2; cat "$scratch/stderr" >&2; exit 1; }

# Any other reader failure (a digest mismatch, a malformed label) refuses without pulling.
LABEL_EXIT=1
if resolve; then
  echo "Expected a reader failure to refuse the deployment" >&2; exit 1
fi
[[ -z "${LH_DEPLOYMENT_BUILD_IDENTITY:-}" ]] || { echo "Expected no identity after a refusal" >&2; exit 1; }
[[ ! -s "$FAKE_DOCKER_LOG" ]] || { echo "Expected no fallback pull after a reader failure" >&2; exit 1; }
grep -q "refusing deployment without immutable identity evidence" "$scratch/stderr" || {
  echo "Expected the refusal message" >&2; cat "$scratch/stderr" >&2; exit 1; }

# An identity the caller already holds (the build job's own output) is kept and nothing is read.
LABEL_EXIT=1
export LH_DEPLOYMENT_BUILD_IDENTITY='{"commit":"from-the-build-job"}'
: >"$FAKE_DOCKER_LOG"
_lh_hosted_resolve_build_identity "$image"
[[ "$LH_DEPLOYMENT_BUILD_IDENTITY" == '{"commit":"from-the-build-job"}' ]] || { echo "Expected the given identity to stand" >&2; exit 1; }
unset LH_DEPLOYMENT_BUILD_IDENTITY

# The real reader is what the helper calls by default.
unset -f _lh_hosted_read_build_identity_label
# shellcheck disable=SC1091
source "$ROOT_DIR/lib/hosted-instance.sh"
if out="$(_lh_hosted_read_build_identity_label "ghcr.io/cipher982/longhouse-runtime:mutable" 2>&1)"; then
  echo "Expected the real reader to refuse a tag reference" >&2; exit 1
fi
[[ "$out" == *"image-build-identity: ERROR"* ]] || { echo "Expected the real reader's error, got: $out" >&2; exit 1; }

echo "hosted build identity tests passed"
