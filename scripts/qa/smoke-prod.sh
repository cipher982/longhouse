#!/bin/bash

# Production Smoke Test for Longhouse (split frontend/backend)
#
# Usage:
#   ./scripts/smoke-prod.sh           # default: hosted instance + auth + basic LLM
#   ./scripts/smoke-prod.sh --quick   # public health only
#   ./scripts/smoke-prod.sh --fast    # deploy-blocking health/config/assets/auth-gate + browser-cookie & device-token checks
#   ./scripts/smoke-prod.sh --full    # default + CRUD + infra
#   ./scripts/smoke-prod.sh --no-llm  # skip LLM capability check
#   ./scripts/smoke-prod.sh --wait    # wait 90s then test (post-deploy)
#
# Environment:
#   INSTANCE_SUBDOMAIN          - Hosted instance subdomain (defaults to $LONGHOUSE_DEFAULT_SUBDOMAIN or demo when control-plane auth is configured)
#   CONTROL_PLANE_URL           - Control-plane base URL for hosted instance resolution
#   CONTROL_PLANE_ADMIN_TOKEN   - Admin token for hosted control-plane resolution (or set direct FRONTEND_URL/API_URL instead)
#   FRONTEND_URL / API_URL      - Optional direct URL overrides when not resolving via control plane
#   SMOKE_BROWSER_SESSION_TOKEN - __Host-lh_session session cookie minted by canary_tenant.py mint-browser-session
#   SMOKE_RUNTIME_TOKEN         - Short-lived zdt_ device token minted by canary_tenant.py mint

set -e

# Local convenience only; CI authority comes exclusively from workflow env.
ROOT_DIR="$(cd "$(dirname "$0")/../.." && pwd)"
if [[ -z "${CI:-}" && -f "$ROOT_DIR/.env" ]]; then
    set -a
    # shellcheck disable=SC1090
    . "$ROOT_DIR/.env"
    set +a
fi

HOSTED_INSTANCE_HELPER="$ROOT_DIR/scripts/lib/hosted-instance.sh"
if [[ ! -f "$HOSTED_INSTANCE_HELPER" ]]; then
    echo "Hosted instance helper missing: $HOSTED_INSTANCE_HELPER" >&2
    exit 1
fi

# shellcheck disable=SC1090
. "$HOSTED_INSTANCE_HELPER"

if ! command -v jq >/dev/null 2>&1; then
    echo "Missing jq. Install it first (brew install jq)." >&2
    exit 1
fi

INSTANCE_SUBDOMAIN="${INSTANCE_SUBDOMAIN:-}"
FRONTEND_URL="${FRONTEND_URL:-}"
API_URL="${API_URL:-$FRONTEND_URL}"
BROWSER_TIMELINE_SESSIONS_PATH="/api/timeline/sessions?limit=1"

lh_hosted_prepare_target "$INSTANCE_SUBDOMAIN" "$FRONTEND_URL" "$API_URL" "${LONGHOUSE_DEFAULT_SUBDOMAIN:-demo}"
FRONTEND_URL="$LH_TARGET_FRONTEND_URL"
API_URL="$LH_TARGET_API_URL"
INSTANCE_SUBDOMAIN="${LH_TARGET_SUBDOMAIN:-$INSTANCE_SUBDOMAIN}"

CONTROL_PLANE_URL="${CONTROL_PLANE_URL:-${CP_URL:-https://control.longhouse.ai}}"
CP_URL="${CP_URL:-$CONTROL_PLANE_URL}"
WAIT_SECS="${WAIT_SECS:-90}"
SMOKE_CURL_MAX_TIME="${SMOKE_CURL_MAX_TIME:-5}"
# Each check is one request, and right after a deploy one of them sometimes gets no answer at all (HTTP 000, an
# empty body) while the runtime is fine: five Release runs failed that way on 2026-12-11, canary and dogfood in the
# same second once. Every request here retries a failed transfer twice. Without --fail an HTTP status is not a
# curl error, so a 401 or 404 is graded at once; a 5xx or 429 is retried, then graded.
curl() {
    command curl --retry 2 --retry-all-errors --retry-delay 1 "$@"
}
# How long a degraded-but-ready runtime may take to settle after a restart before the health contract fails.
# Seven canary jobs on 2026-12-07 failed on a bare "degraded" seconds after the deploy; the log now names the checks
# that degraded it (the public /api/health body carries their names in `reasons`, never their detail).
SMOKE_HEALTH_SETTLE_SECONDS="${SMOKE_HEALTH_SETTLE_SECONDS:-120}"
SMOKE_HEALTH_SETTLE_INTERVAL="${SMOKE_HEALTH_SETTLE_INTERVAL:-5}"
SMOKE_CP_UNAVAILABLE_SECONDS="${SMOKE_CP_UNAVAILABLE_SECONDS:-180}"
INSTANCE_AUTH_ENABLED="unknown"

# Counters
PASSED=0
FAILED=0
WARNINGS=0

# Colors
RED='\033[0;31m'
GREEN='\033[0;32m'
YELLOW='\033[1;33m'
BLUE='\033[0;34m'
NC='\033[0m'

# Detect timeout command (GNU timeout not available on macOS)
if command -v timeout &> /dev/null; then
    TIMEOUT_CMD="timeout"
elif command -v gtimeout &> /dev/null; then
    TIMEOUT_CMD="gtimeout"
else
    # Fallback: no timeout (warn user)
    TIMEOUT_CMD=""
fi

pass() { echo -e "  ${GREEN}✓${NC} $1"; PASSED=$((PASSED + 1)); }
fail() { echo -e "  ${RED}✗${NC} $1"; FAILED=$((FAILED + 1)); }
warn() { echo -e "  ${YELLOW}⚠${NC} $1"; WARNINGS=$((WARNINGS + 1)); }
info() { echo -e "  ${BLUE}ℹ${NC} $1"; }

new_message_id() {
    (uuidgen 2>/dev/null || cat /proc/sys/kernel/random/uuid 2>/dev/null || echo "smoke-$(date +%s)") | tr '[:upper:]' '[:lower:]'
}

section() {
    echo ""
    echo "--- $1 ---"
}

# Wait for API readiness to return a healthy/ready status. Archive-only
# degradation is still ready: hot catalog/control routes remain available.
wait_for_health() {
    local url="${1:-$API_URL/api/readyz}"
    local max_attempts="${2:-45}"   # 45 * 2s = 90s max
    local interval="${3:-2}"
    local required_consecutive=3

    local attempt=0
    local consecutive_ok=0

    echo -e "${YELLOW}Waiting for API health...${NC}"

    while [[ $attempt -lt $max_attempts ]]; do
        attempt=$((attempt + 1))

        local response
        response=$(curl -s --max-time 5 "$url" 2>/dev/null || echo '{}')

        local status
        status=$(echo "$response" | jq -r '.status // "unknown"' 2>/dev/null)

        if [[ "$status" == "healthy" || "$status" == "ok" || "$status" == "ready" || "$status" == "ready_with_archive_degraded" ]]; then
            consecutive_ok=$((consecutive_ok + 1))
            if [[ $consecutive_ok -ge $required_consecutive ]]; then
                echo -e "${GREEN}✓${NC} API ready after $attempt attempts"
                return 0
            fi
        else
            consecutive_ok=0
        fi

        # Show progress every 5 attempts
        if [[ $((attempt % 5)) -eq 0 ]]; then
            echo -e "  ${BLUE}...${NC} attempt $attempt/$max_attempts (status: $status)"
        fi

        sleep "$interval"
    done

    echo -e "${YELLOW}⚠${NC} Health check timeout after $attempt attempts - proceeding anyway"
    return 0  # Don't fail - let tests run and report actual failures
}

# Run a test and keep going even if it fails (so we can report a full summary).
run_test() {
    "$@" || true
}

# Test HTTP endpoint
test_http() {
    local name="$1"
    local url="$2"
    local expected="$3"
    local method="${4:-GET}"
    local data="${5:-}"

    local args="-s --connect-timeout 5 --max-time $SMOKE_CURL_MAX_TIME -o /dev/null -w %{http_code}"
    [[ "$method" != "GET" ]] && args="$args -X $method"
    [[ -n "$data" ]] && args="$args -H 'Content-Type: application/json' -d '$data'"

    local status
    if ! status=$(eval "curl $args '$url'" 2>/dev/null); then
        status="000"
    fi

    if [[ "$status" == "$expected" ]]; then
        pass "$name ($status)"
        return 0
    else
        fail "$name (expected $expected, got $status)"
        return 1
    fi
}

# Test HTTP with cookie auth
test_http_auth() {
    local name="$1"
    local url="$2"
    local expected="$3"
    local cookie_jar="$4"
    local method="${5:-GET}"
    local data="${6:-}"

    local args="-s --connect-timeout 5 --max-time $SMOKE_CURL_MAX_TIME -o /dev/null -w %{http_code} -b $cookie_jar"
    [[ "$method" != "GET" ]] && args="$args -X $method"
    [[ -n "$data" ]] && args="$args -H 'Content-Type: application/json' -d '$data'"

    local status
    if ! status=$(eval "curl $args '$url'" 2>/dev/null); then
        status="000"
    fi

    if [[ "$status" == "$expected" ]]; then
        pass "$name ($status)"
        return 0
    else
        fail "$name (expected $expected, got $status)"
        return 1
    fi
}

# Test HTTP with bearer auth
test_http_bearer() {
    local name="$1"
    local url="$2"
    local expected="$3"
    local token="$4"
    local method="${5:-GET}"
    local data="${6:-}"

    local args="-s --connect-timeout 5 --max-time $SMOKE_CURL_MAX_TIME -o /dev/null -w %{http_code} -H 'Authorization: Bearer $token'"
    [[ "$method" != "GET" ]] && args="$args -X $method"
    [[ -n "$data" ]] && args="$args -H 'Content-Type: application/json' -d '$data'"

    local status
    if ! status=$(eval "curl $args '$url'" 2>/dev/null); then
        status="000"
    fi

    if [[ "$status" == "$expected" ]]; then
        pass "$name ($status)"
        return 0
    else
        fail "$name (expected $expected, got $status)"
        return 1
    fi
}

smoke_cookie_name() {
    if [[ "$API_URL" == https://* ]]; then
        printf '%s' "__Host-lh_session"
    else
        printf '%s' "longhouse_session"
    fi
}

# Test HTTP with a named header (e.g. Cookie or X-Agents-Token) and optional jq assertion.
# If out_var is given, stores the response body path? No, prints compact failure details and removes the tempfile.
test_http_header_json() {
    local name="$1"
    local url="$2"
    local expected="$3"
    local header="$4"
    local jq_expr="${5:-}"
    local out_file="${6:-}"

    local body_file status snippet
    body_file=$(mktemp)
    if ! status=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" \
        -H "$header" -o "$body_file" -w '%{http_code}' "$url" 2>/dev/null); then
        status="000"
    fi

    if [[ "$status" != "$expected" ]]; then
        snippet=$(head -c 160 "$body_file" | tr '\r\n' ' ')
        rm -f "$body_file"
        fail "$name (expected $expected, got $status${snippet:+: $snippet})"
        return 1
    fi

    if [[ -n "$jq_expr" ]]; then
        if ! jq -e "$jq_expr" "$body_file" >/dev/null 2>&1; then
            snippet=$(head -c 160 "$body_file" | tr '\r\n' ' ')
            rm -f "$body_file"
            fail "$name ($status, JSON shape check '$jq_expr' failed${snippet:+: $snippet})"
            return 1
        fi
    fi

    if [[ -n "$out_file" ]]; then
        cp "$body_file" "$out_file"
    fi
    rm -f "$body_file"
    pass "$name ($status)"
    return 0
}

# Bounded SSE header probe: expects HTTP 200 + text/event-stream within 3s.
test_http_sse_cookie() {
    local name="$1"
    local url="$2"
    local token="$3"
    local cookie_name hdr_file status_line content_type
    cookie_name="$(smoke_cookie_name)"
    hdr_file=$(mktemp)

    # Call command curl directly so the expected 3s SSE read timeout (exit 28) is not retried.
    command curl -s --connect-timeout 5 --max-time 3 \
        -H "Cookie: ${cookie_name}=${token}" \
        -H "Accept: text/event-stream" \
        -D "$hdr_file" -o /dev/null "$url" 2>/dev/null || true

    status_line=$(head -n 1 "$hdr_file" | tr -d '\r')
    content_type=$(grep -i '^content-type:' "$hdr_file" | head -n 1 | tr -d '\r')
    rm -f "$hdr_file"

    if [[ "$status_line" =~ ^HTTP/[0-9.]+\ 200 ]] && echo "$content_type" | grep -qi 'text/event-stream'; then
        pass "$name (200 text/event-stream)"
        return 0
    else
        fail "$name (expected 200 text/event-stream, got '${status_line:-no response}' '${content_type:-no content-type}')"
        return 1
    fi
}

# Verify that hashed JS/CSS bundles referenced by index.html actually serve 200.
test_frontend_assets() {
    local html_file assets asset_count asset status
    html_file=$(mktemp)
    if ! status=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" \
        -o "$html_file" -w '%{http_code}' "$FRONTEND_URL/" 2>/dev/null); then
        status="000"
    fi
    if [[ "$status" != "200" ]]; then
        rm -f "$html_file"
        fail "Frontend index HTML fetch for asset check (got $status)"
        return 1
    fi

    assets=$(grep -oE '/assets/[^"'\'' <>]+\.(js|css)' "$html_file" | sort -u || true)
    rm -f "$html_file"

    if [[ -z "$assets" ]] || ! echo "$assets" | grep -q '\.js$'; then
        fail "Frontend index HTML missing hashed /assets/*.js bundle reference"
        return 1
    fi

    asset_count=0
    while IFS= read -r asset; do
        [[ -z "$asset" ]] && continue
        asset_count=$((asset_count + 1))
        if ! status=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" \
            -o /dev/null -w '%{http_code}' "${FRONTEND_URL%/}${asset}" 2>/dev/null); then
            status="000"
        fi
        if [[ "$status" != "200" ]]; then
            fail "Frontend asset ${asset} (expected 200, got $status)"
            return 1
        fi
    done <<< "$assets"

    pass "Frontend bundles ($asset_count hashed assets served 200)"
    return 0
}

# Test JSON field
test_json() {
    local name="$1"
    local url="$2"
    local jq_path="$3"
    local expected="$4"

    local value
    value=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$url" 2>/dev/null | jq -r "$jq_path" 2>/dev/null || echo "ERROR")

    if [[ "$value" == "$expected" ]]; then
        pass "$name ($jq_path = $value)"
        return 0
    else
        fail "$name ($jq_path expected '$expected', got '$value')"
        return 1
    fi
}

# Accept typed archive-only degradation, but never infer readiness from the
# broad health status alone. /readyz returns 503 for live-lane failures.
# The canary control plane restarts whenever its own lane activates a new image (15-100 s of Cloudflare 502),
# which is not this runtime's fault: Release 47981294465 failed its canary smoke on one such 502. A control-plane
# check waits out a 000/502/503/504 for up to SMOKE_CP_UNAVAILABLE_SECONDS; any other answer is graded at once.
test_http_through_restart() {
    local name="$1" url="$2" expected="$3" status
    local deadline=$((SECONDS + SMOKE_CP_UNAVAILABLE_SECONDS))
    while :; do
        if ! status=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" -o /dev/null -w '%{http_code}' "$url" 2>/dev/null); then
            status="000"
        fi
        if [[ "$status" == "$expected" ]]; then
            pass "$name ($status)"
            return 0
        fi
        if [[ "$status" =~ ^(000|502|503|504)$ && $SECONDS -lt $deadline ]]; then
            echo "    $name answered $status (restarting?); retrying for up to $((deadline - SECONDS))s"
            sleep 5
            continue
        fi
        fail "$name (expected $expected, got $status)"
        return 1
    done
}

test_health_contract() {
    local name="$1"
    local health_url="$2"
    local ready_url="$3"
    local health_body health_status reasons ready_status ready_code ready_file
    local settle_deadline=$((SECONDS + SMOKE_HEALTH_SETTLE_SECONDS))

    while :; do
        health_body=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$health_url" 2>/dev/null || true)
        health_status=$(jq -r '.status // "unknown"' <<<"$health_body" 2>/dev/null || echo "ERROR")
        # /api/health names the checks that moved it off healthy (names only; detail stays behind auth).
        reasons=$(jq -r '(.reasons // []) | join(",")' <<<"$health_body" 2>/dev/null || true)
        ready_file=$(mktemp)
        if ! ready_code=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" -o "$ready_file" -w '%{http_code}' "$ready_url" 2>/dev/null); then
            ready_code="000"
        fi
        ready_status=$(jq -r '.status // "unknown"' "$ready_file" 2>/dev/null || echo "ERROR")
        rm -f "$ready_file"

        # Readiness has to be graded, not just printed. This fetched readyz and then
        # returned pass on the health status alone, so a runtime whose catalogd was
        # answering but unusable went green here while readyz was already 503ing.
        if [[ "$health_status" == "healthy" || "$health_status" == "ok" ]]; then
            if [[ "$ready_code" != "200" ]]; then
                fail "$name (health=$health_status but readyz=$ready_code $ready_status)"
                return 1
            fi
            pass "$name (health=$health_status readyz=$ready_status)"
            return 0
        fi
        if [[ "$health_status" == "degraded" && "$ready_code" == "200" && "$ready_status" == "ready_with_archive_degraded" ]]; then
            warn "$name (archive degraded; hot lane ready)"
            return 0
        fi
        # A runtime that just restarted can report degraded for a few seconds while background
        # work (titles, the catalog reader) catches up. Wait a bounded time for a settled verdict.
        if [[ "$health_status" == "degraded" && "$ready_code" == "200" && $SECONDS -lt $settle_deadline ]]; then
            echo "    health=degraded reasons=${reasons:-none}; waiting up to $((settle_deadline - SECONDS))s for it to settle"
            sleep "$SMOKE_HEALTH_SETTLE_INTERVAL"
            continue
        fi
        fail "$name (health=$health_status reasons=${reasons:-none} readyz=$ready_status HTTP $ready_code)"
        return 1
    done
}

test_json_eventually() {
    local name="$1"
    local url="$2"
    local jq_path="$3"
    local expected="$4"
    local max_attempts="${5:-15}"
    local interval="${6:-2}"

    local attempt=0
    local value="unknown"
    while [[ $attempt -lt $max_attempts ]]; do
        attempt=$((attempt + 1))
        value=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$url" 2>/dev/null | jq -r "$jq_path" 2>/dev/null || echo "ERROR")
        if [[ "$value" == "$expected" ]]; then
            pass "$name ($jq_path = $value after $attempt attempts)"
            return 0
        fi
        sleep "$interval"
    done

    fail "$name ($jq_path expected '$expected', got '$value' after $max_attempts attempts)"
    return 1
}

# Test CORS preflight
test_cors() {
    local name="$1"
    local url="$2"
    local origin="$3"

    local allow_origin
    allow_origin=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" -I -X OPTIONS "$url" \
        -H "Origin: $origin" \
        -H "Access-Control-Request-Method: POST" 2>/dev/null | \
        grep -i "access-control-allow-origin" | tr -d '\r' | awk '{print $2}')

    if [[ "$allow_origin" == "$origin" ]]; then
        pass "$name CORS allows $origin"
        return 0
    else
        fail "$name CORS does not allow $origin (got: $allow_origin)"
        return 1
    fi
}

# Test runtime config
test_config() {
    local config
    config=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$FRONTEND_URL/config.js" 2>/dev/null)

    local api_url
    api_url=$(echo "$config" | grep -o 'API_BASE_URL *= *"[^"]*"' | sed 's/.*"\([^"]*\)".*/\1/')

    local api_expected
    local api_expected_with_suffix
    api_expected="${API_URL%/}"
    api_expected_with_suffix="${api_expected}/api"

    if [[ "$api_url" == "$api_expected" || "$api_url" == "$api_expected_with_suffix" ]]; then
        pass "Runtime config: API_BASE_URL = $api_url"
        return 0
    fi

    # Same-origin deployments use a relative /api base.
    if [[ "$api_url" == "/api" && "${API_URL%/}" == "${FRONTEND_URL%/}" ]]; then
        pass "Runtime config: API_BASE_URL = $api_url"
        return 0
    else
        fail "Runtime config: API_BASE_URL incorrect ($api_url)"
        return 1
    fi
}

# Check Caddy for errors (optional - requires SSH access)
test_caddy() {
    local errors
    # grep -c returns exit code 1 if no matches (but still outputs "0")
    errors=$(ssh runtime-host "docker logs zerg-caddy 2>&1 | tail -50 | grep -c 'ambiguous site definition'" 2>/dev/null) || true
    # Trim whitespace
    errors=$(echo "$errors" | tr -d '[:space:]')

    if [[ -z "$errors" ]]; then
        warn "Could not check Caddy (SSH not available)"
        return 0  # Don't fail on missing SSH - it's optional
    elif [[ "$errors" == "0" ]]; then
        pass "Caddy: No ambiguous site errors"
        return 0
    else
        fail "Caddy: $errors ambiguous site errors in recent logs"
        return 1
    fi
}

run_health_checks() {
    run_test test_http "API health" "$API_URL/api/health" "200"
    run_test test_health_contract "Health contract" "$API_URL/api/health" "$API_URL/api/readyz"
    # /api/health hides per-check internals from unauthenticated callers, so read
    # auth state from the public /api/system/info (auth_disabled) instead of
    # .checks.environment.auth_enabled, and verify DB readiness via /api/readyz
    # (the purpose-built probe that 503s when the DB is unavailable).
    INSTANCE_AUTH_DISABLED=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$API_URL/api/system/info" 2>/dev/null | jq -r 'if (.auth_disabled | type) == "boolean" then .auth_disabled else "unknown" end' 2>/dev/null)
    if [[ "$INSTANCE_AUTH_DISABLED" == "false" ]]; then
        pass "Auth enabled (true)"
        INSTANCE_AUTH_ENABLED="true"
    elif [[ "$INSTANCE_AUTH_DISABLED" == "true" ]]; then
        pass "Auth enabled (false)"
        INSTANCE_AUTH_ENABLED="false"
    else
        warn "Auth enabled state unknown ($INSTANCE_AUTH_DISABLED)"
        INSTANCE_AUTH_ENABLED="unknown"
    fi
    run_test test_http "DB ready (readyz)" "$API_URL/api/readyz" "200"
}

run_frontend_checks() {
    run_test test_http "Landing page" "$FRONTEND_URL" "200"
    run_test test_http "Timeline page" "$FRONTEND_URL/timeline" "200"
    run_test test_http "New session page" "$FRONTEND_URL/timeline/new" "200"
    run_test test_http "Machines page" "$FRONTEND_URL/machines" "200"
    run_test test_frontend_assets
    run_test test_config
}

run_cross_service_checks() {
    # The longhouse.ai apex and its public demo were retired on 2026-10-14
    # (zerg's Caddyfile answers `respond 410` for the apex and www/demo; the
    # longhouse-demo container is stopped). There is no public surface left to
    # assert, so this suite checks the control plane and the hosted instance
    # only. If the demo comes back, restore its checks from git history.

    # Control plane health
    run_test test_http_through_restart "CP health endpoint" "$CP_URL/health" "200"
    run_test test_json_eventually "CP health status" "$CP_URL/health" ".status" "ok"
}

run_cors_checks() {
    if [[ "${API_URL%/}" == "${FRONTEND_URL%/}" ]]; then
        info "CORS checks skipped (same-origin deployment)"
        return 0
    fi

    run_test test_cors "Auth endpoint" "$API_URL/api/auth/google" "$FRONTEND_URL"
}

run_auth_gate_checks() {
    run_test test_http_header_json "Auth status (no session)" "$API_URL/api/auth/status" "200" "Accept: application/json" '.authenticated == false'
    run_test test_http "Users/me (no auth)" "$API_URL/api/users/me" "401"

    # Core browser timeline routes (including Rust-intercepted routes) and agent search must fail closed.
    run_test test_http "Timeline sessions (no auth)" "$API_URL/api/timeline/sessions" "401"
    run_test test_http "Timeline summary (no auth)" "$API_URL/api/timeline/sessions/summary" "401"
    run_test test_http "Timeline filters (no auth)" "$API_URL/api/timeline/filters" "401"
    run_test test_http "Timeline workspaces (no auth)" "$API_URL/api/timeline/machines/unauth-probe/workspaces" "401"
    run_test test_http "Agents semantic search (no auth)" "$API_URL/api/agents/sessions/semantic" "401"
}

PROBE_DEVICE_ID="smoke-probe"

# Exercise the hosted browser session cookie (__Host-lh_session) across browser routes, including SSE.
run_hosted_browser_cookie_checks() {
    local token="${SMOKE_BROWSER_SESSION_TOKEN:-}"
    if [[ -z "$token" ]]; then
        info "SMOKE_BROWSER_SESSION_TOKEN not set - skipping hosted browser-cookie checks"
        return 0
    fi

    local cookie_header sessions_file machines_file first_session_id first_device_id
    cookie_header="Cookie: $(smoke_cookie_name)=${token}"
    sessions_file=$(mktemp)
    machines_file=$(mktemp)

    run_test test_http_header_json "Browser auth status (session cookie)" "$API_URL/api/auth/status" "200" "$cookie_header" '.authenticated == true'
    run_test test_http_header_json "Browser users/me (session cookie)" "$API_URL/api/users/me" "200" "$cookie_header" '.id != null'
    run_test test_http_header_json "Browser timeline sessions (session cookie)" "$API_URL/api/timeline/sessions?limit=5" "200" "$cookie_header" '(.sessions | type == "array")' "$sessions_file"
    run_test test_http_header_json "Browser timeline summary (session cookie)" "$API_URL/api/timeline/sessions/summary" "200" "$cookie_header" '(type == "object")'
    run_test test_http_header_json "Browser timeline filters (session cookie)" "$API_URL/api/timeline/filters" "200" "$cookie_header" '(type == "object")'
    run_test test_http_header_json "Browser machines list (session cookie)" "$API_URL/api/timeline/machines" "200" "$cookie_header" '(.machines | type == "array")' "$machines_file"

    first_device_id=$(jq -r '.machines[0].device_id // empty' "$machines_file" 2>/dev/null || true)
    if [[ -n "$first_device_id" ]]; then
        PROBE_DEVICE_ID="$first_device_id"
    fi
    run_test test_http_header_json "Browser machine workspaces (session cookie)" "$API_URL/api/timeline/machines/${PROBE_DEVICE_ID}/workspaces?limit=12" "200" "$cookie_header" '(.workspaces | type == "array")'
    run_test test_http_header_json "Browser machine models (session cookie)" "$API_URL/api/timeline/machines/${PROBE_DEVICE_ID}/models" "200" "$cookie_header" '(.providers | type == "array")'
    run_test test_http_header_json "Browser recall lexical (session cookie)" "$API_URL/api/timeline/recall?query=smoke&max_results=3&mode=lexical" "200" "$cookie_header" '(type == "object")'
    run_test test_http_sse_cookie "Browser timeline SSE stream (session cookie)" "$API_URL/api/timeline/sessions/stream" "$token"

    first_session_id=$(jq -r '.sessions[0].id // empty' "$sessions_file" 2>/dev/null || true)
    if [[ -n "$first_session_id" ]]; then
        run_test test_http_header_json "Browser session workspace (session cookie)" "$API_URL/api/timeline/sessions/${first_session_id}/workspace?limit=5" "200" "$cookie_header" '(type == "object")'
        run_test test_http_header_json "Browser session turn-index (session cookie)" "$API_URL/api/timeline/sessions/${first_session_id}/turn-index" "200" "$cookie_header" '(type == "object")'
    fi

    rm -f "$sessions_file" "$machines_file"
}

# Exercise machine/device-token (X-Agents-Token) routes across Python and Rust handlers.
run_device_token_checks() {
    local token="${SMOKE_RUNTIME_TOKEN:-}"
    if [[ -z "$token" ]]; then
        info "SMOKE_RUNTIME_TOKEN not set - skipping device-token checks"
        return 0
    fi

    local agent_header today
    agent_header="X-Agents-Token: ${token}"
    today="$(date -u +%Y-%m-%d)"

    run_test test_http_header_json "Agents sessions (device token)" "$API_URL/api/agents/sessions?limit=5" "200" "$agent_header" '(.sessions | type == "array")'
    run_test test_http_header_json "Agents machine workspaces (device token)" "$API_URL/api/agents/machines/${PROBE_DEVICE_ID}/workspaces?limit=12" "200" "$agent_header" '(.workspaces | type == "array")'
    run_test test_http_header_json "Agents search coverage (device token)" "$API_URL/api/agents/search/coverage" "200" "$agent_header" '(type == "object")'
    run_test test_http_header_json "Agents recall lexical (device token)" "$API_URL/api/agents/recall?query=smoke&max_results=2&mode=lexical" "200" "$agent_header" '(type == "object")'
    run_test test_http_header_json "Agents worklog day (device token)" "$API_URL/api/agents/worklog/day?date=${today}" "200" "$agent_header" '(type == "object")'
}

# Parse args
MODE="default" # quick | fast | default | full
QUICK=0
FAST=0
FULL=0
WAIT=0
RUN_LLM=1
while [[ $# -gt 0 ]]; do
    case $1 in
        --quick) QUICK=1; MODE="quick"; shift ;;
        --fast) FAST=1; MODE="fast"; shift ;;
        --full) FULL=1; MODE="full"; shift ;;
        --no-llm) RUN_LLM=0; shift ;;
        --wait) WAIT=1; shift ;;
        --chat) FULL=1; MODE="full"; info "--chat is deprecated; use --full"; shift ;;
        -h|--help)
            echo "Usage: ./scripts/smoke-prod.sh [--quick] [--fast] [--full] [--no-llm] [--wait]"
            exit 0
            ;;
        *) shift ;;
    esac
done

if [[ $QUICK -eq 1 && ($FAST -eq 1 || $FULL -eq 1) ]]; then
    info "--quick ignores --fast/--full"
    MODE="quick"
elif [[ $FAST -eq 1 && $FULL -eq 1 ]]; then
    info "--fast ignores --full"
    MODE="fast"
fi

echo ""
echo "================================================"
echo "  Longhouse Production Smoke Test"
echo "================================================"
echo "  Frontend:  $FRONTEND_URL"
echo "  API:       $API_URL"
echo "  CP:        $CP_URL"
echo "================================================"
echo ""

# Wait if requested - polls health instead of static sleep
if [[ $WAIT -eq 1 ]]; then
    wait_for_health "$API_URL/api/readyz"
    echo ""
fi

# === Quick mode: just health checks ===
if [[ "$MODE" == "quick" ]]; then
    section "Health (quick)"
    run_test test_http "API health" "$API_URL/api/health" "200"
    run_test test_http "Frontend" "$FRONTEND_URL" "200"
    echo ""
    echo "================================================"
    echo -e "  Quick: ${GREEN}$PASSED passed${NC}, ${RED}$FAILED failed${NC}"
    echo "================================================"
    exit $FAILED
fi

# === Fast mode: deploy-blocking checks with no hosted login-token exchange ===
if [[ "$MODE" == "fast" ]]; then
    section "Health"
    run_test test_http "API health" "$API_URL/api/health" "200"
    if [[ $FAILED -gt 0 ]]; then
        echo ""
        echo "================================================"
        echo -e "  ${RED}Fast smoke failed during API health check: $FAILED failed${NC}, ${GREEN}$PASSED passed${NC}, ${YELLOW}$WARNINGS warnings${NC}"
        echo "================================================"
        exit $FAILED
    fi
    run_test test_health_contract "Health contract" "$API_URL/api/health" "$API_URL/api/readyz"
    INSTANCE_AUTH_DISABLED=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$API_URL/api/system/info" 2>/dev/null | jq -r 'if (.auth_disabled | type) == "boolean" then .auth_disabled else "unknown" end' 2>/dev/null)
    if [[ "$INSTANCE_AUTH_DISABLED" == "false" ]]; then
        pass "Auth enabled (true)"
        INSTANCE_AUTH_ENABLED="true"
    elif [[ "$INSTANCE_AUTH_DISABLED" == "true" ]]; then
        pass "Auth enabled (false)"
        INSTANCE_AUTH_ENABLED="false"
    else
        warn "Auth enabled state unknown ($INSTANCE_AUTH_DISABLED)"
        INSTANCE_AUTH_ENABLED="unknown"
    fi
    run_test test_http "DB ready (readyz)" "$API_URL/api/readyz" "200"
    if [[ $FAILED -gt 0 ]]; then
        echo ""
        echo "================================================"
        echo -e "  ${RED}Fast smoke failed during health checks: $FAILED failed${NC}, ${GREEN}$PASSED passed${NC}, ${YELLOW}$WARNINGS warnings${NC}"
        echo "================================================"
        exit $FAILED
    fi

    section "Frontend"
    run_frontend_checks

    section "Cross-Service"
    run_cross_service_checks

    section "CORS"
    run_cors_checks

    if [[ "$INSTANCE_AUTH_ENABLED" != "false" ]]; then
        section "Auth gates (unauthenticated)"
        run_auth_gate_checks

        if [[ -n "${SMOKE_BROWSER_SESSION_TOKEN:-}" || -n "${SMOKE_RUNTIME_TOKEN:-}" ]]; then
            section "Authenticated (browser cookie + device token)"
            run_hosted_browser_cookie_checks
            run_device_token_checks
        fi
    else
        info "Unauthenticated auth-gate checks skipped (auth_enabled=$INSTANCE_AUTH_ENABLED)"
    fi

    echo ""
    echo "================================================"
    if [[ $FAILED -eq 0 ]]; then
        echo -e "  ${GREEN}Fast smoke passed: $PASSED passed${NC}"
        [[ $WARNINGS -gt 0 ]] && echo -e "  ${YELLOW}$WARNINGS warnings${NC}"
    else
        echo -e "  ${RED}$FAILED failed${NC}, ${GREEN}$PASSED passed${NC}, ${YELLOW}$WARNINGS warnings${NC}"
    fi
    echo "================================================"
    exit $FAILED
fi

# === Default smoke ===
section "Health"
run_health_checks

section "Frontend"
run_frontend_checks

section "Cross-Service"
run_cross_service_checks

section "CORS"
run_cors_checks

section "Auth gates (unauthenticated)"
run_auth_gate_checks

# Authenticated tests (hosted login-token flow when auth is enabled)
if [[ "$INSTANCE_AUTH_ENABLED" == "true" ]]; then
    if [[ -z "$INSTANCE_SUBDOMAIN" ]]; then
        echo ""
        warn "Auth enabled but INSTANCE_SUBDOMAIN is not set - skipping authenticated + LLM tests"
    else
        section "Authenticated"

        if [[ -n "${SMOKE_BROWSER_SESSION_TOKEN:-}" ]]; then
            pass "Hosted browser session cookie configured"
            run_hosted_browser_cookie_checks
        else
            info "SMOKE_BROWSER_SESSION_TOKEN unavailable - skipping hosted browser-cookie checks"
        fi

        if [[ -n "${SMOKE_RUNTIME_TOKEN:-}" ]]; then
            pass "Hosted runtime token configured"
            run_test test_http_bearer "User profile (authed)" "$API_URL/api/users/me" "200" "$SMOKE_RUNTIME_TOKEN"
            # Browser-auth smoke must stay on the browser-owned timeline API.
            run_test test_http_bearer "Timeline sessions (authed)" "$API_URL$BROWSER_TIMELINE_SESSIONS_PATH" "200" "$SMOKE_RUNTIME_TOKEN"
            run_device_token_checks

            if [[ $RUN_LLM -eq 1 ]]; then
                llm_available=$(curl -s --connect-timeout 5 --max-time "$SMOKE_CURL_MAX_TIME" "$API_URL/api/system/capabilities" 2>/dev/null | jq -r '.llm_available // "unknown"' 2>/dev/null)
                if [[ "$llm_available" != "true" ]]; then
                    warn "LLM unavailable (llm_available=$llm_available) - skipping LLM tests"
                else
                    info "LLM available but legacy chat smoke path removed; no LLM smoke tests"
                fi
            else
                info "LLM test skipped (--no-llm)"
            fi

            if [[ "$MODE" == "full" ]]; then
                info "Full authenticated canaries removed with the old chat path"
            else
                info "Full tests skipped (pass --full to enable CRUD/infra)"
            fi
        else
            warn "SMOKE_RUNTIME_TOKEN unavailable - skipping authenticated + LLM tests"
        fi
    fi
elif [[ "$INSTANCE_AUTH_ENABLED" == "false" ]]; then
    echo ""
    info "Auth disabled on target - skipping authenticated + LLM tests"
else
    echo ""
    warn "Auth state unknown - skipping authenticated + LLM tests"
fi


if [[ "$MODE" == "full" ]]; then
    section "Infrastructure"
    run_test test_caddy
fi

# Summary
echo ""
echo "================================================"
if [[ $FAILED -eq 0 ]]; then
    echo -e "  ${GREEN}All $PASSED tests passed!${NC}"
    [[ $WARNINGS -gt 0 ]] && echo -e "  ${YELLOW}$WARNINGS warnings${NC}"
else
    echo -e "  ${RED}$FAILED failed${NC}, ${GREEN}$PASSED passed${NC}, ${YELLOW}$WARNINGS warnings${NC}"
fi
echo "================================================"
exit $FAILED
