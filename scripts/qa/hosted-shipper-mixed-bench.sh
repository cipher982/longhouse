#!/usr/bin/env bash
# Run the mixed live/archive shipper bench against a hosted Runtime Host.

set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

# Local convenience only; CI authority comes exclusively from workflow env.
if [[ -z "${CI:-}" && -f "$ROOT_DIR/.env" ]]; then
  set -a
  # shellcheck disable=SC1090
  . "$ROOT_DIR/.env"
  set +a
fi

# shellcheck disable=SC1091
. "$ROOT_DIR/scripts/lib/hosted-instance.sh"

INSTANCE_SUBDOMAIN="${QA_INSTANCE_SUBDOMAIN:-${INSTANCE_SUBDOMAIN:-${LONGHOUSE_DEFAULT_SUBDOMAIN:-demo}}}"
FRONTEND_URL="${QA_INSTANCE_URL:-${PLAYWRIGHT_BASE_URL:-${FRONTEND_URL:-}}}"
API_URL="${PLAYWRIGHT_API_BASE_URL:-${API_URL:-$FRONTEND_URL}}"

lh_hosted_prepare_target "$INSTANCE_SUBDOMAIN" "$FRONTEND_URL" "$API_URL" "${LONGHOUSE_DEFAULT_SUBDOMAIN:-demo}"
API_URL="$LH_TARGET_API_URL"
INSTANCE_SUBDOMAIN="${LH_TARGET_SUBDOMAIN:-$INSTANCE_SUBDOMAIN}"

LH_BENCH_DEVICE_TOKEN_ID=""
LH_BENCH_ACCESS_TOKEN=""

cleanup_ephemeral_device_token() {
  if [[ -z "$LH_BENCH_DEVICE_TOKEN_ID" || -z "${LONGHOUSE_DEVICE_TOKEN:-}" ]]; then
    return 0
  fi

  if ! lh_hosted_revoke_device_token "$LONGHOUSE_DEVICE_TOKEN" "$LH_BENCH_DEVICE_TOKEN_ID" "$API_URL" >/dev/null 2>&1; then
    echo "Warning: failed to revoke hosted shipper bench device token $LH_BENCH_DEVICE_TOKEN_ID" >&2
  fi
}

resolve_ship_machine_id() {
  local api_url="$1"
  local device_token="$2"
  local response_file=""
  local http_code=""
  local machine_id=""

  response_file="$(mktemp)"
  if ! http_code="$(curl -sS -o "$response_file" -w "%{http_code}" \
    --connect-timeout 10 --max-time 30 \
    -H "X-Agents-Token: ${device_token}" \
    "${api_url%/}/api/agents/storage/v2/capabilities")"; then
    http_code="000"
  fi

  if [[ "$http_code" != "200" ]]; then
    echo "Failed to negotiate storage-v2 capabilities at ${api_url} (HTTP ${http_code})" >&2
    rm -f "$response_file"
    return 1
  fi

  machine_id="$(python3 -c 'import json,sys; print(json.load(sys.stdin)["machine_id"])' <"$response_file")" || {
    echo "storage-v2 capabilities response missing machine_id" >&2
    rm -f "$response_file"
    return 1
  }
  rm -f "$response_file"

  if [[ -z "$machine_id" ]]; then
    echo "storage-v2 capabilities returned an empty machine_id" >&2
    return 1
  fi

  printf '%s\n' "$machine_id"
}

if [[ -z "${LONGHOUSE_DEVICE_TOKEN:-}" ]]; then
  if [[ -z "${SMOKE_RUNTIME_TOKEN:-}" ]]; then
    echo "Set LONGHOUSE_DEVICE_TOKEN or SMOKE_RUNTIME_TOKEN before hosted shipper bench." >&2
    exit 1
  fi

  echo "Provisioning ephemeral hosted shipper bench device token for $INSTANCE_SUBDOMAIN..." >&2
  LH_BENCH_ACCESS_TOKEN="$SMOKE_RUNTIME_TOKEN"
  IFS=$'\t' read -r LH_BENCH_DEVICE_TOKEN_ID LONGHOUSE_DEVICE_TOKEN <<< \
    "$(lh_hosted_create_device_token "$LH_BENCH_ACCESS_TOKEN" "$API_URL" "hosted-shipper-bench-${INSTANCE_SUBDOMAIN}-${RANDOM}")"
  export LONGHOUSE_DEVICE_TOKEN
  trap cleanup_ephemeral_device_token EXIT
fi

echo "Resolving authenticated storage-v2 machine identity..." >&2
SHIP_MACHINE_ID="$(resolve_ship_machine_id "$API_URL" "$LONGHOUSE_DEVICE_TOKEN")"

echo "Running hosted mixed live/archive shipper bench against $API_URL" >&2
# A caller may pass an engine; otherwise this builds one from the checkout (the runtime
# image carries only longhouse-normalizer).
if [[ -n "${LONGHOUSE_ENGINE_BIN:-}" ]]; then
  engine_binary="$LONGHOUSE_ENGINE_BIN"
  [[ -x "$engine_binary" ]] || { echo "LONGHOUSE_ENGINE_BIN is not executable: $engine_binary" >&2; exit 1; }
else
  python3 "$ROOT_DIR/scripts/build/generate_build_identity.py"
  # `ci`, not `release`: this cold-builds in a throwaway container, and release (LTO, one codegen unit) took
  # 11 minutes for a few seconds of measurement. The bench measures the server, not the client build.
  cargo_profile="${CARGO_PROFILE:-ci}"
  python3 "$ROOT_DIR/scripts/build/cargo.py" exec -- build \
    --manifest-path "$ROOT_DIR/engine/Cargo.toml" \
    --profile "$cargo_profile" --bin longhouse-engine
  engine_binary="$(python3 "$ROOT_DIR/scripts/build/cargo.py" artifact --profile "$cargo_profile" --bin longhouse-engine)"
fi
echo "Shipper bench engine: $("$engine_binary" --version) ($engine_binary)" >&2
"$engine_binary" bench \
  --synthetic-files "${HOSTED_SHIPPER_BENCH_FILES:-4}" \
  --synthetic-events-per-file "${HOSTED_SHIPPER_BENCH_EVENTS_PER_FILE:-40}" \
  --synthetic-bytes-per-event "${HOSTED_SHIPPER_BENCH_BYTES_PER_EVENT:-1024}" \
  --level L3 \
  --ship-url "$API_URL" \
  --ship-token "$LONGHOUSE_DEVICE_TOKEN" \
  --ship-machine-id "$SHIP_MACHINE_ID" \
  --ship-concurrency "${HOSTED_SHIPPER_BENCH_CONCURRENCY:-3}" \
  --mixed-live-count "${HOSTED_SHIPPER_BENCH_LIVE_COUNT:-6}" \
  --mixed-live-max-p95-ms "${HOSTED_SHIPPER_BENCH_LIVE_MAX_P95_MS:-10000}"
