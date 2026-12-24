#!/usr/bin/env bash

_lh_hosted_python_bin() {
  if [[ -n "${LH_HOSTED_PYTHON_BIN:-}" ]]; then
    printf '%s\n' "$LH_HOSTED_PYTHON_BIN"
    return 0
  fi

  if command -v python3 >/dev/null 2>&1; then
    LH_HOSTED_PYTHON_BIN="python3"
  elif command -v python >/dev/null 2>&1; then
    LH_HOSTED_PYTHON_BIN="python"
  else
    echo "Missing python3/python for hosted-instance helper" >&2
    return 1
  fi

  export LH_HOSTED_PYTHON_BIN
  printf '%s\n' "$LH_HOSTED_PYTHON_BIN"
}

_lh_hosted_json_object() {
  local python_bin
  python_bin="$(_lh_hosted_python_bin)" || return 1

  "$python_bin" - "$@" <<'PY'
import json
import sys

args = sys.argv[1:]
if len(args) % 2 != 0:
    raise SystemExit("Expected even key/value pairs")

payload = {}
for index in range(0, len(args), 2):
    payload[args[index]] = args[index + 1]

print(json.dumps(payload, separators=(",", ":")), end="")
PY
}

lh_hosted_require_env() {
  local name=""
  for name in "$@"; do
    if [[ -z "$(printenv "$name")" ]]; then
      echo "Missing required environment variable: ${name}" >&2
      return 1
    fi
  done
}

_lh_hosted_is_retryable_http_code() {
  case "${1:-}" in
    000|408|409|425|429|500|502|503|504|520|521|522|523|524|525|526)
      return 0
      ;;
    *)
      return 1
      ;;
  esac
}

_lh_hosted_retry_sleep() {
  local attempt="${1:-1}"
  local delay=1
  if [[ "$attempt" -gt 1 ]]; then
    delay="$attempt"
  fi
  if [[ "$delay" -gt 3 ]]; then
    delay=3
  fi
  if [[ "$attempt" -gt 5 ]]; then
    delay=5
  fi
  sleep "$delay"
}

# Whether a control-plane call that answered `code` on try `attempt` (started at $SECONDS = `started`) may try
# again. Any retryable code gets `max_attempts` tries. A control plane that is not answering at all (000, a 502-504
# or a Cloudflare 52x while its container restarts: 15-100 s per activation on the canary, and Release jobs failed on
# 2026-12-08 after the five tries, about 10 s) is waited out for LH_HOSTED_CP_UNAVAILABLE_SECONDS (default 180).
_lh_hosted_should_retry() {
  local code="$1" attempt="$2" max_attempts="$3" started="$4"
  _lh_hosted_is_retryable_http_code "$code" || return 1
  [[ "$attempt" -lt "$max_attempts" ]] && return 0
  case "$code" in
    000|502|503|504|520|521|522|523|524)
      (( SECONDS - started < ${LH_HOSTED_CP_UNAVAILABLE_SECONDS:-180} ))
      ;;
    *)
      return 1
      ;;
  esac
}

_lh_hosted_parse_instance_row() {
  local response_file="$1"
  local subdomain="$2"
  local python_bin
  python_bin="$(_lh_hosted_python_bin)" || return 1

  "$python_bin" - "$response_file" "$subdomain" <<'PY'
import json
import sys

response_file, subdomain = sys.argv[1], sys.argv[2]
with open(response_file, encoding="utf-8") as handle:
    payload = json.load(handle)

for instance in payload.get("instances", []):
    if instance.get("subdomain") != subdomain:
        continue
    instance_id = instance.get("id")
    url = instance.get("url")
    if not instance_id or not url:
        sys.exit(3)
    status = instance.get("status")
    server = instance.get("server")
    data_path = instance.get("data_path")

    def clean(value):
        return str("" if value is None else value).replace("\t", " ").replace("\n", " ")

    print(
        "\t".join(
            [
                clean(instance_id),
                clean(url),
                clean(subdomain),
                clean(status),
                clean(server),
                clean(data_path),
            ]
        )
    )
    sys.exit(0)

sys.exit(2)
PY
}

lh_hosted_resolve_instance() {
  local subdomain="$1"
  local response_file=""
  local http_code=""
  local parsed=""
  local parse_status=0
  local attempt=1
  local max_attempts=5
  local started=$SECONDS

  lh_hosted_prepare_control_plane_auth || return 1

  while :; do
    response_file="$(mktemp)"
    if ! http_code="$(curl -sS -o "$response_file" -w "%{http_code}" \
      --connect-timeout 10 --max-time 30 \
      -H "X-Admin-Token: ${CONTROL_PLANE_ADMIN_TOKEN}" \
      "${CONTROL_PLANE_URL%/}/api/instances")"; then
      http_code="000"
    fi

    if [[ "$http_code" == "200" ]]; then
      break
    fi

    if _lh_hosted_should_retry "$http_code" "$attempt" "$max_attempts" "$started"; then
      echo "Transient control-plane instance lookup failure (HTTP ${http_code}); retrying (${attempt}/${max_attempts})..." >&2
      rm -f "$response_file"
      _lh_hosted_retry_sleep "$attempt"
      attempt=$((attempt + 1))
      continue
    fi

    echo "Failed to list control-plane instances (HTTP ${http_code})" >&2
    cat "$response_file" >&2
    rm -f "$response_file"
    return 1
  done

  if parsed="$(_lh_hosted_parse_instance_row "$response_file" "$subdomain")"; then
    :
  else
    parse_status=$?
    case "$parse_status" in
      2)
        echo "Instance not found for subdomain: ${subdomain}" >&2
        ;;
      3)
        echo "Control-plane instance payload missing id/url for subdomain: ${subdomain}" >&2
        ;;
      *)
        rm -f "$response_file"
        return 1
        ;;
    esac
    rm -f "$response_file"
    return 1
  fi

  rm -f "$response_file"
  IFS=$'\t' read -r LH_INSTANCE_ID LH_INSTANCE_URL LH_INSTANCE_SUBDOMAIN LH_INSTANCE_STATUS LH_INSTANCE_SERVER LH_INSTANCE_DATA_PATH <<< "$parsed"
  export LH_INSTANCE_ID LH_INSTANCE_URL LH_INSTANCE_SUBDOMAIN LH_INSTANCE_STATUS LH_INSTANCE_SERVER LH_INSTANCE_DATA_PATH
}

lh_hosted_default_control_plane_url() {
  CONTROL_PLANE_URL="${CONTROL_PLANE_URL:-${CP_URL:-https://control.longhouse.ai}}"
  CP_URL="$CONTROL_PLANE_URL"
  export CONTROL_PLANE_URL CP_URL
}

lh_hosted_prepare_control_plane_auth() {
  lh_hosted_default_control_plane_url
  CONTROL_PLANE_ADMIN_TOKEN="${CONTROL_PLANE_ADMIN_TOKEN:-${ADMIN_TOKEN:-}}"
  export CONTROL_PLANE_ADMIN_TOKEN
  if ! lh_hosted_require_env CONTROL_PLANE_URL CONTROL_PLANE_ADMIN_TOKEN; then
    echo "Set CONTROL_PLANE_ADMIN_TOKEN or ADMIN_TOKEN before using hosted control-plane helpers. Secret loading is intentionally external so Longhouse stays provider-agnostic." >&2
    return 1
  fi
}

lh_hosted_prepare_target() {
  local subdomain="${1:-}"
  local frontend_url="${2:-}"
  local api_url="${3:-}"
  local default_subdomain="${4:-}"

  lh_hosted_default_control_plane_url

  if [[ -z "$subdomain" && -z "$frontend_url" && -n "$default_subdomain" ]]; then
    subdomain="$default_subdomain"
  fi

  if [[ -n "$subdomain" ]]; then
    lh_hosted_resolve_instance "$subdomain" || return 1
    frontend_url="${frontend_url:-$LH_INSTANCE_URL}"
    api_url="${api_url:-${frontend_url}}"
    subdomain="$LH_INSTANCE_SUBDOMAIN"
  else
    api_url="${api_url:-$frontend_url}"
  fi

  if [[ -z "$frontend_url" || -z "$api_url" ]]; then
    echo "Set INSTANCE_SUBDOMAIN + CONTROL_PLANE_* or FRONTEND_URL/API_URL before preparing hosted target. Secret sourcing stays outside the repo so operators can use any manager they want." >&2
    return 1
  fi

  LH_TARGET_SUBDOMAIN="$subdomain"
  LH_TARGET_FRONTEND_URL="$frontend_url"
  LH_TARGET_API_URL="$api_url"
  export LH_TARGET_SUBDOMAIN LH_TARGET_FRONTEND_URL LH_TARGET_API_URL
}

_lh_hosted_parse_device_token_payload() {
  local response_file="$1"
  local python_bin
  python_bin="$(_lh_hosted_python_bin)" || return 1

  "$python_bin" - "$response_file" <<'PY'
import json
import sys

with open(sys.argv[1], encoding="utf-8") as handle:
    payload = json.load(handle)

token_id = payload.get("id")
token = payload.get("token")
if not token_id or not token:
    sys.exit(1)
print(f"{token_id}\t{token}")
PY
}

lh_hosted_create_device_token() {
  local access_token="$1"
  local api_url="$2"
  local device_id="${3:-hosted-smoke-$(date +%Y%m%d-%H%M%S)-$RANDOM}"
  local response_file=""
  local http_code=""
  local payload=""
  local parsed=""
  local attempt=1
  local max_attempts=5

  if [[ -z "$access_token" || -z "$api_url" ]]; then
    echo "Usage: lh_hosted_create_device_token <access_token> <api_url> [device_id]" >&2
    return 1
  fi

  # A device token cannot mint another (minting needs a recent sign-in). The
  # standing QA credential is itself a device token, so it is used as is:
  # prints "standing<TAB>token", and revoking "standing" is a no-op.
  if [[ "$access_token" == zdt_* ]]; then
    printf 'standing\t%s\n' "$access_token"
    return 0
  fi

  payload="$(_lh_hosted_json_object device_id "$device_id")" || return 1
  while [[ "$attempt" -le "$max_attempts" ]]; do
    response_file="$(mktemp)"
    if ! http_code="$(curl -sS -o "$response_file" -w "%{http_code}" \
      --connect-timeout 10 --max-time 30 \
      -X POST \
      -H "Authorization: Bearer ${access_token}" \
      -H "Content-Type: application/json" \
      -d "$payload" \
      "${api_url%/}/api/devices/tokens")"; then
      http_code="000"
    fi

    if [[ "$http_code" == "200" || "$http_code" == "201" ]]; then
      break
    fi

    if [[ "$attempt" -lt "$max_attempts" ]] && _lh_hosted_is_retryable_http_code "$http_code"; then
      echo "Transient device-token creation failure at ${api_url} (HTTP ${http_code}); retrying (${attempt}/${max_attempts})..." >&2
      rm -f "$response_file"
      _lh_hosted_retry_sleep "$attempt"
      attempt=$((attempt + 1))
      continue
    fi

    echo "Failed to create device token at ${api_url} (HTTP ${http_code})" >&2
    cat "$response_file" >&2
    rm -f "$response_file"
    return 1
  done

  parsed="$(_lh_hosted_parse_device_token_payload "$response_file")" || {
    echo "Device-token response missing id/token for ${device_id}" >&2
    rm -f "$response_file"
    return 1
  }

  rm -f "$response_file"
  printf '%s\n' "$parsed"
}

lh_hosted_revoke_device_token() {
  local access_token="$1"
  local token_id="$2"
  local api_url="$3"
  local response_file=""
  local http_code=""

  if [[ -z "$access_token" || -z "$token_id" || -z "$api_url" ]]; then
    echo "Usage: lh_hosted_revoke_device_token <access_token> <token_id> <api_url>" >&2
    return 1
  fi
  if [[ "$token_id" == "standing" ]]; then
    return 0
  fi

  response_file="$(mktemp)"
  http_code="$(curl -sS -o "$response_file" -w "%{http_code}" \
    -X DELETE \
    -H "Authorization: Bearer ${access_token}" \
    "${api_url%/}/api/devices/tokens/${token_id}")"

  if [[ "$http_code" != "200" && "$http_code" != "204" ]]; then
    echo "Failed to revoke device token ${token_id} at ${api_url} (HTTP ${http_code})" >&2
    cat "$response_file" >&2
    rm -f "$response_file"
    return 1
  fi

  rm -f "$response_file"
}
