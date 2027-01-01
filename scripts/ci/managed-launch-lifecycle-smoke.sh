#!/usr/bin/env bash
# Drive a real `longhouse <provider>` launch against a REAL Runtime Host.
#
# Why this exists
# ---------------
# `longhouse cursor` was dead for 4 days 21 hours behind green CI. The only job
# that ran any `longhouse <provider>` entrypoint was
# scripts/ci/native-installer-smoke.sh, whose fake Runtime Host returns a
# coordination token for any request carrying a session_id. A server-side
# provider gate is structurally invisible to it: the fake cannot refuse, so it
# cannot catch a refusal.
#
# That smoke deliberately traps python/uv to prove the native device path needs
# no Python, so a real server cannot live inside it. This is the separate lane:
# a real FastAPI Runtime Host with a real SQLite database, real device-token
# auth, real request validation, and real token policy -- the four things a
# hand-written fake reimplements badly, and exactly where the outage lived.
#
# Provider binaries stay scripted. The gap that mattered was the server. The
# fake Cursor below proves only Longhouse lifecycle/control plumbing: it does
# not produce a provider transcript or qualify real Cursor hook behavior.
#
# Engine-compat mode (scripts/qa/engine-compat-suite.sh): with
# LIFECYCLE_PREVIOUS_RELEASE_DIR naming a directory that holds the previous
# release's `longhouse` and `longhouse-engine`, this proves that pair against
# the candidate Runtime Host instead of a pair built from this tree: Helm
# launch, send, interrupt and terminate for each provider, and a Console turn
# started through the Runtime Host. It skips the fault matrix, which proves the
# facade against a misbehaving host and is not about version skew.
set -euo pipefail

ROOT_DIR="$(git rev-parse --show-toplevel)"
if ! python3 "$ROOT_DIR/scripts/qa/test_boundary.py"; then
  echo "managed lifecycle smoke requires an isolated worker; use make test-managed-launch-lifecycle" >&2
  exit 2
fi
# Codex's per-session Unix socket must fit the platform SUN_LEN limit. Keep the
# smoke root short so the test exercises lifecycle behavior rather than the
# host's unusually long default macOS TMPDIR prefix.
mkdir -p /tmp/lh
TEST_ROOT="$(mktemp -d /tmp/lh/XXXXXX)"
HOME_DIR="$TEST_ROOT/home"
BIN_DIR="$TEST_ROOT/bin"
SERVER_LOG="$TEST_ROOT/server.log"
SERVER_PID=""
ENGINE_LOG="$TEST_ROOT/engine.log"
ENGINE_PID=""
CLAUDE_CONTROL_PID=""
CLAUDE_CHANNEL_PID=""
CURSOR_CONTROL_PID=""
PORT="${LONGHOUSE_LIFECYCLE_SMOKE_PORT:-0}"

FAULT_PROXY_PID=""
FAULT_URL=""
FAULT_WORKER_PIDS=()
CLEANUP_FAILURE=0
FAILURE_ARTIFACT_DIR=""

descendant_pids() {
  local parent="$1" child
  for child in $(pgrep -P "$parent" 2>/dev/null || true); do
    printf '%s\n' "$child"
    descendant_pids "$child"
  done
}

process_is_alive() {
  local pid="$1" state
  kill -0 "$pid" 2>/dev/null || return 1
  state="$(ps -o stat= -p "$pid" 2>/dev/null | tr -d '[:space:]')"
  [[ "$state" != Z* && "$state" != X* ]]
}

retain_failure_diagnostics() {
  local reason="$1" file name
  mkdir -p "$ROOT_DIR/artifacts/reliability-kernel" || return 0
  FAILURE_ARTIFACT_DIR="$(mktemp -d "$ROOT_DIR/artifacts/reliability-kernel/managed-launch-lifecycle-failure.XXXXXX" 2>/dev/null || true)"
  [[ -n "$FAILURE_ARTIFACT_DIR" ]] || return 0
  printf '%s\n' "$reason" >"$FAILURE_ARTIFACT_DIR/reason.txt"
  printf 'scratch_root=%s\n' "$TEST_ROOT" >"$FAILURE_ARTIFACT_DIR/ownership.txt"
  # Whole logs, not tails: the runner (and this scratch root) is gone once the
  # job ends, and a 503 from catalogd is explained by what catalogd logged
  # seconds earlier. Capped per file so one runaway log cannot fill the upload.
  for file in "$SERVER_LOG" "$ENGINE_LOG" "$TEST_ROOT"/*.out "$TEST_ROOT"/*.log; do
    [[ -f "$file" ]] || continue
    name="$(basename "$file")"
    tail -c 20000000 "$file" >"$FAILURE_ARTIFACT_DIR/$name" 2>/dev/null || true
  done
  for file in "$HOME_DIR/.longhouse/logs"/* "$HOME_DIR/.longhouse/agent/logs"/* "$HOME_DIR/.longhouse"/*.log; do
    [[ -f "$file" ]] || continue
    tail -c 5000000 "$file" >"$FAILURE_ARTIFACT_DIR/engine-home-$(basename "$file")" 2>/dev/null || true
  done
  # Tenant data dir summary: file sizes and mtimes (database, WAL, catalogd
  # socket dir), plus the guest's disk state at the moment of failure.
  {
    echo "# tenant data dir: $TEST_ROOT"
    find "$TEST_ROOT" -maxdepth 3 -not -path "$TEST_ROOT/bin/*" -not -path "$HOME_DIR/.cache/*" \
      -exec ls -ld {} + 2>/dev/null || true
    echo; echo "# df"; df -h "$TEST_ROOT" 2>/dev/null || true
    echo; echo "# loadavg"; cat /proc/loadavg 2>/dev/null || uptime 2>/dev/null || true
    echo; echo "# pressure"; cat /proc/pressure/io /proc/pressure/cpu 2>/dev/null || true
  } >"$FAILURE_ARTIFACT_DIR/tenant-data-summary.txt" 2>&1
  ps -axo pid=,ppid=,command= >"$FAILURE_ARTIFACT_DIR/processes.txt" 2>/dev/null || true
  echo "retained failure diagnostics: $FAILURE_ARTIFACT_DIR" >&2
}

# Terminate one child and reap it, but never wait on it forever.
#
# `kill` followed by a bare `wait` assumes the child's graceful shutdown always
# finishes. The Machine Agent's does not always: under this suite's session
# churn it can stall on its first SIGTERM and only exit on a second, which
# turns a passing run into a job that spends its whole CI timeout inside the
# exit trap. The watchdog bounds that without hiding a slow shutdown, because
# a child that needed the SIGKILL still took the full grace period.
stop_child() {
  local pid="$1" label="${2:-child}" watchdog descendants child remaining
  [[ -n "$pid" ]] || return 0
  descendants="$(descendant_pids "$pid")"
  for child in $descendants; do
    kill "$child" 2>/dev/null || true
  done
  kill "$pid" 2>/dev/null || true
  (
    sleep 10
    # Say so. A stalled shutdown that is silently killed looks exactly like a
    # clean one, which is how a daemon that never exits on SIGTERM stayed
    # invisible behind a passing suite.
    if kill -9 "$pid" 2>/dev/null; then
      echo "warning: $label ignored SIGTERM for 10s and was killed" >&2
    fi
  ) &
  watchdog=$!
  wait "$pid" 2>/dev/null || true
  kill "$watchdog" 2>/dev/null || true
  wait "$watchdog" 2>/dev/null || true
  for child in $descendants; do
    if process_is_alive "$child"; then
      kill -9 "$child" 2>/dev/null || true
    fi
  done
  # SIGKILL is asynchronous for descendants we do not own as direct children.
  # Give the kernel a bounded observation window before declaring teardown done.
  for _ in $(seq 1 50); do
    remaining=0
    for child in $descendants; do
      if process_is_alive "$child"; then
        remaining=1
        break
      fi
    done
    [[ "$remaining" == "0" ]] && break
    sleep 0.1
  done
  for child in $descendants; do
    if process_is_alive "$child"; then
      echo "warning: $label left owned descendant $child running" >&2
      CLEANUP_FAILURE=1
    fi
  done
}

cleanup() {
  local exit_status=$?
  if [[ "$exit_status" != "0" && -z "$FAILURE_ARTIFACT_DIR" ]]; then
    retain_failure_diagnostics "lifecycle smoke exited with status $exit_status"
  fi
  local worker
  for worker in ${FAULT_WORKER_PIDS[@]+"${FAULT_WORKER_PIDS[@]}"}; do
    stop_child "$worker" "fault matrix worker"
  done
  stop_child "$FAULT_PROXY_PID" "fault proxy"
  stop_child "$CURSOR_CONTROL_PID" "cursor control"
  stop_child "$CLAUDE_CONTROL_PID" "claude control"
  stop_child "$CLAUDE_CHANNEL_PID" "claude channel control"
  stop_child "$ENGINE_PID" "machine agent"
  stop_child "$SERVER_PID" "runtime host"
  if [[ "${LONGHOUSE_KEEP_LIFECYCLE_SMOKE_ROOT:-0}" == "1" ]]; then
    echo "preserved lifecycle smoke root: $TEST_ROOT" >&2
  else
    rm -rf "$TEST_ROOT"
  fi
  if [[ "$CLEANUP_FAILURE" == "1" ]]; then
    exit_status=1
  fi
  return "$exit_status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

fail() {
  echo "FAIL: $*" >&2
  echo "--- server log tail ---" >&2
  tail -40 "$SERVER_LOG" >&2 || true
  # What the Machine Agent still holds undelivered and what it said about it:
  # a run that never ends is a delivery question before it is a server one.
  echo "--- engine log tail ---" >&2
  tail -60 "$ENGINE_LOG" >&2 2>/dev/null || true
  # `connect` writes its tracing to the daily file, not stdout: that file is
  # where a stuck outbox POST or a control-channel reconnect shows up.
  for file in "$HOME_DIR/.longhouse/logs"/engine.log.* "$HOME_DIR/.longhouse/agent/logs"/engine.log.*; do
    [[ -f "$file" ]] || continue
    echo "--- $(basename "$file") (last 80 lines) ---" >&2
    tail -80 "$file" >&2 || true
  done
  echo "--- runtime-events outbox (pending, dead-letter) ---" >&2
  ls -la --time-style=full-iso "$HOME_DIR/.longhouse/agent/runtime-events-outbox" >&2 2>/dev/null || true
  for file in "$HOME_DIR/.longhouse/agent/runtime-events-outbox"/*.json; do
    [[ -f "$file" ]] || continue
    echo "$(basename "$file"): $(head -c 600 "$file")" >&2
  done
  ls -la --time-style=full-iso "$HOME_DIR/.longhouse/agent/runtime-events-outbox/dead-letter" >&2 2>/dev/null || true
  echo "--- live runs and connections ---" >&2
  sqlite3 "$TEST_ROOT/longhouse.db" \
    "SELECT 'run', id, provider, started_at, ended_at, exit_status FROM live_session_runs ORDER BY started_at;" \
    "SELECT 'conn', run_id, state, released_at, control_state, control_observed_at, control_valid_until, control_granted_ops_json FROM live_session_connections ORDER BY run_id;" >&2 2>/dev/null || true
  retain_failure_diagnostics "$*"
  exit 1
}

mkdir -p "$HOME_DIR" "$BIN_DIR"

# ---------------------------------------------------------------------------
# Build the real facade + engine pair
# ---------------------------------------------------------------------------
if [[ -n "${LIFECYCLE_PREVIOUS_RELEASE_DIR:-}" ]]; then
  for binary in longhouse longhouse-engine; do
    [[ -x "$LIFECYCLE_PREVIOUS_RELEASE_DIR/$binary" ]] \
      || fail "previous release has no executable $binary in $LIFECYCLE_PREVIOUS_RELEASE_DIR"
    cp "$LIFECYCLE_PREVIOUS_RELEASE_DIR/$binary" "$BIN_DIR/$binary"
  done
  echo "engine-compat: previous release $("$BIN_DIR/longhouse-engine" --version 2>&1 | head -1)"
else
  # The `ci-test` profile, the same one the Engine tests job builds: the fixture
  # image (docker/test.dockerfile) ships its dependencies precompiled, so this
  # compiles only the longhouse-engine crate. This proves lifecycle plumbing
  # against a real Runtime Host, not optimized codegen; ci-test leaves the engine
  # crate unoptimized. CARGO_PROFILE still overrides it for a local rerun. The
  # feature set is every ci-test engine's (ENGINE_TEST_FEATURES in the Makefile),
  # so a lane that already built the engine is not made to build it again.
  LIFECYCLE_CARGO_PROFILE="${CARGO_PROFILE:-ci-test}"
  python3 "$ROOT_DIR/scripts/build/generate_build_identity.py" >/dev/null
  python3 "$ROOT_DIR/scripts/build/cargo.py" exec -- build \
    --manifest-path "$ROOT_DIR/engine/Cargo.toml" --profile "$LIFECYCLE_CARGO_PROFILE" \
    --features qa-fault-injection --bin longhouse --bin longhouse-engine >/dev/null
  cp "$(python3 "$ROOT_DIR/scripts/build/cargo.py" artifact --profile "$LIFECYCLE_CARGO_PROFILE" --bin longhouse)" \
    "$BIN_DIR/longhouse"
  cp "$(python3 "$ROOT_DIR/scripts/build/cargo.py" artifact --profile "$LIFECYCLE_CARGO_PROFILE" --bin longhouse-engine)" \
    "$BIN_DIR/longhouse-engine"
fi

# Both Runtime Host and providers must use the disposable identity, even when
# this proof is launched from a managed session with inherited machine config.
export HOME="$HOME_DIR"
export LONGHOUSE_HOME="$HOME_DIR/.longhouse"
export XDG_CONFIG_HOME="$HOME_DIR/.config"
export XDG_DATA_HOME="$HOME_DIR/.local/share"
export XDG_STATE_HOME="$HOME_DIR/.local/state"
export XDG_CACHE_HOME="$HOME_DIR/.cache"
export LONGHOUSE_ORIGIN_KIND=test_or_canary
export LONGHOUSE_LAUNCH_ACTOR=automation
export LONGHOUSE_LAUNCH_SURFACE=test
unset CODEX_HOME CLAUDE_CONFIG_DIR LONGHOUSE_IS_SIDECHAIN
unset LONGHOUSE_API_URL LONGHOUSE_SERVER_URL LONGHOUSE_URL LONGHOUSE_DEVICE_TOKEN
echo "owned lifecycle proof root: $TEST_ROOT"

# ---------------------------------------------------------------------------
# Start a real Runtime Host
# ---------------------------------------------------------------------------
# Picking an ephemeral port by bind-then-close leaves a window where another
# process can take it before the Runtime Host binds, which is a sporadic CI
# failure rather than a real one. Try a few times instead of assuming the race
# does not happen.
resolve_longhouse_server_bin() {
  if [[ -n "${LONGHOUSE_SERVER_BIN:-}" && -x "$LONGHOUSE_SERVER_BIN" ]]; then
    printf '%s\n' "$LONGHOUSE_SERVER_BIN"
    return 0
  fi
  local candidate
  for candidate in \
    "$ROOT_DIR/runtime-host/target/ci-test/longhouse-server" \
    "/work/.build/runtime-host-target/ci-test/longhouse-server" \
    "$ROOT_DIR/runtime-host/target/release/longhouse-server" \
    "$ROOT_DIR/runtime-host/target/debug/longhouse-server"; do
    if [[ -x "$candidate" ]]; then
      printf '%s\n' "$candidate"
      return 0
    fi
  done
  if command -v longhouse-server >/dev/null 2>&1; then
    command -v longhouse-server
    return 0
  fi
  echo "missing compiled longhouse-server binary; run make ensure-runtime-host-test-bins or make build-runtime-host" >&2
  return 1
}

LONGHOUSE_SERVER_RESOLVED="$(resolve_longhouse_server_bin)"

start_runtime_host() {
  local attempt
  for attempt in 1 2 3 4 5; do
    if [[ "${LONGHOUSE_LIFECYCLE_SMOKE_PORT:-0}" != "0" ]]; then
      PORT="$LONGHOUSE_LIFECYCLE_SMOKE_PORT"
    else
      PORT="$(python3 -c 'import socket; s=socket.socket(); s.bind(("127.0.0.1",0)); print(s.getsockname()[1]); s.close()')"
    fi
    BASE_URL="http://127.0.0.1:$PORT"
    (
      cd "$ROOT_DIR"
      unset TESTING
      AUTH_DISABLED=0 \
      SINGLE_TENANT=1 \
      LONGHOUSE_PASSWORD="$LIFECYCLE_PASSWORD" \
      LLM_DISABLED=1 \
      LOG_LEVEL=WARNING \
      DATABASE_URL="sqlite:///$TEST_ROOT/longhouse.db" \
      JWT_SECRET="lifecycle-smoke-jwt-secret" \
      FERNET_SECRET="$FERNET" \
      INTERNAL_API_SECRET="lifecycle-smoke-internal-secret" \
      exec "$LONGHOUSE_SERVER_RESOLVED" serve --host 127.0.0.1 --port "$PORT" --database "$TEST_ROOT/longhouse.db" >"$SERVER_LOG" 2>&1
    ) &
    SERVER_PID=$!

    # Wait on readiness, not liveness. `/api/health` answers as soon as uvicorn
    # is serving, while this suite runs with the live catalog on and reaches
    # catalogd on its very first request. `/api/readyz` is the probe that
    # already gates on a catalogd ping, so it is the honest gate for what the
    # first section actually depends on.
    local _
    for _ in $(seq 1 240); do
      if curl -fsS -o /dev/null "$BASE_URL/api/readyz" 2>/dev/null; then return 0; fi
      if ! kill -0 "$SERVER_PID" 2>/dev/null; then break; fi
      sleep 0.5
    done

    stop_child "$SERVER_PID" "runtime host startup"
    SERVER_PID=""
    if [[ "${LONGHOUSE_LIFECYCLE_SMOKE_PORT:-0}" != "0" ]]; then
      break
    fi
    echo "runtime host did not come up on port $PORT; retrying on a new port" >&2
  done
  return 1
}

FERNET="$(cd "$ROOT_DIR/server" && uv run python -c 'from cryptography.fernet import Fernet; print(Fernet.generate_key().decode())')"
LIFECYCLE_PASSWORD="$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')"

start_runtime_host || fail "Runtime Host never became healthy"
echo "runtime host up on $BASE_URL"

DEVICE_ID="11111111-1111-4111-8111-111111111111"
BROWSER_TOKEN="$(curl -fsS -X POST "$BASE_URL/api/auth/password" \
  -H 'content-type: application/json' \
  -d "$(LIFECYCLE_PASSWORD="$LIFECYCLE_PASSWORD" python3 -c 'import json, os; print(json.dumps({"password": os.environ["LIFECYCLE_PASSWORD"]}))')" \
  | python3 -c 'import sys, json; print(json.load(sys.stdin)["token"])')"
mint_device_token() {
  curl -fsS -X POST "$BASE_URL/api/devices/tokens" \
    -H 'content-type: application/json' \
    -H "Authorization: Bearer $BROWSER_TOKEN" \
    -d "{\"name\":\"lifecycle-smoke\",\"device_id\":\"$DEVICE_ID\"}" \
    | python3 -c 'import sys, json; print(json.load(sys.stdin)["token"])'
}
DEVICE_TOKEN="$(mint_device_token)"
[[ "$DEVICE_TOKEN" == zdt_* ]] || fail "expected a real device token, got ${DEVICE_TOKEN:0:8}"

launch_payload() {
  local provider="$1" session_id="$2"
  python3 - "$provider" "$session_id" <<'PY'
import json, sys
provider, session_id = sys.argv[1], sys.argv[2]
payload = {
    "cwd": "/tmp",
    "provider": provider,
    "machine_name": "lifecycle-smoke-host",
    "permission_mode": "bypass",
    "launch_actor": "automation",
    "launch_surface": "test",
}
if session_id:
    payload["session_id"] = session_id
print(json.dumps(payload))
PY
}

register() {
  local provider="$1" session_id="${2:-}"
  curl -fsS -X POST "$BASE_URL/api/sessions/managed-local/this-device" \
    -H "X-Agents-Token: $DEVICE_TOKEN" \
    -H 'content-type: application/json' \
    -d "$(launch_payload "$provider" "$session_id")"
}

json_field() {
  python3 -c 'import sys, json; d=json.load(sys.stdin); v=d.get(sys.argv[1]); print("" if v is None else v)' "$1"
}

canonical_owned_run_state() {
  local session_id="$1"
  sqlite3 "$TEST_ROOT/longhouse.db" "
    SELECT COALESCE((
      SELECT CASE
        WHEN run.ended_at IS NULL THEN 'run_open'
        WHEN EXISTS (
          SELECT 1
          FROM live_session_connections AS conn
          WHERE conn.run_id = run.id
            AND conn.released_at IS NULL
            AND conn.state IN ('attached', 'degraded', 'detached')
        ) THEN 'owned_connection_open'
        ELSE 'run_ended'
      END
      FROM live_session_runs AS run
      WHERE run.id = (
        SELECT attempt.run_id
        FROM live_session_launch_attempts AS attempt
        WHERE attempt.session_id = '$session_id'
          AND attempt.run_id IS NOT NULL
        ORDER BY attempt.id DESC
        LIMIT 1
      )
    ), 'unknown');
  "
}

launch_attempt_state() {
  sqlite3 "$TEST_ROOT/longhouse.db" \
    "SELECT state FROM live_session_launch_attempts WHERE session_id = '$1' ORDER BY id DESC LIMIT 1;"
}

# Whether the host holds the machine's word that this session is running.
vouched_for() {
  sqlite3 "$TEST_ROOT/longhouse.db" \
    "SELECT IIF(activity_asserted_at IS NULL, 'no', 'yes') FROM live_session_state WHERE session_id = '$1';"
}

# Only meaningful while launches run one at a time; the concurrent fault matrix
# below reads each launch's own session identity from its output instead.
latest_launch_session_id() {
  sqlite3 "$TEST_ROOT/longhouse.db" \
    "SELECT session_id FROM live_session_launch_attempts ORDER BY id DESC LIMIT 1;"
}

wait_for_value() {
  local description="$1" expected="$2" timeout_secs="$3"
  shift 3
  local deadline=$((SECONDS + timeout_secs)) value=""
  while ((SECONDS < deadline)); do
    if ! value="$("$@")"; then
      fail "$description observation command failed"
    fi
    if [[ "$value" == "$expected" ]]; then
      return 0
    fi
    sleep 0.2
  done
  fail "$description stayed '${value:-empty}', expected '$expected'"
}

send_live() {
  local session_id="$1" message="$2"
  local deadline=$((SECONDS + 60)) response code body
  while ((SECONDS < deadline)); do
    response="$(curl -sS --max-time 40 -w $'\n%{http_code}' -X POST \
      "$BASE_URL/api/agents/sessions/$session_id/send-live" \
      -H "X-Agents-Token: $DEVICE_TOKEN" \
      -H 'content-type: application/json' \
      -d "$(python3 -c 'import json,sys; print(json.dumps({"message":sys.argv[1]}))' "$message")")"
    code="${response##*$'\n'}"
    body="${response%$'\n'*}"
    if [[ "$code" == "200" ]]; then
      printf '%s' "$body"
      return 0
    fi
    if [[ "$code" == "503" ]]; then
      # catalogd outlasted its deadline on a stalled disk: documented
      # backpressure (Retry-After), not a refusal. Wait it out.
      sleep 1
      continue
    fi
    if [[ "$body" == *"Managed control channel is not connected or does not advertise this capability"* ]]; then
      sleep 0.25
      continue
    fi
    if [[ "$code" != "409" || "$body" != *"does not have a live Longhouse control channel"* ]]; then
      printf '%s\n' "$body" >&2
      return 1
    fi
    sleep 0.25
  done
  printf '%s\n' "$body" >&2
  return 1
}

post_live_action() {
  local session_id="$1" action="$2"
  local deadline=$((SECONDS + 60)) response code body
  while ((SECONDS < deadline)); do
    response="$(curl -sS --max-time 40 -w $'\n%{http_code}' -X POST \
      "$BASE_URL/api/agents/sessions/$session_id/$action-live" \
      -H "X-Agents-Token: $DEVICE_TOKEN")"
    code="${response##*$'\n'}"
    body="${response%$'\n'*}"
    if [[ "$code" == "200" ]]; then
      printf '%s' "$body"
      return 0
    fi
    if [[ "$code" == "503" ]]; then
      # catalogd outlasted its deadline on a stalled disk: documented
      # backpressure (Retry-After), not a refusal. Wait it out.
      sleep 1
      continue
    fi
    if [[ "$body" == *"Managed control channel is not connected or does not advertise this capability"* ]]; then
      sleep 0.25
      continue
    fi
    if [[ "$code" != "409" || "$body" != *"does not have a live Longhouse control channel"* ]]; then
      printf '%s\n' "$body" >&2
      return 1
    fi
    sleep 0.25
  done
  printf '%s\n' "$body" >&2
  return 1
}

# Keep provider launches bounded and use the shared PTY harness. The harness
# completes from child status rather than waiting for macOS PTY EOF, which can
# remain unreadable after the child has already been reaped.
run_launch_bounded() {
  local out_file="$1" timeout_secs="$2"
  shift 2
  python3 "$ROOT_DIR/scripts/ci/run-in-pty.py" --timeout "$timeout_secs" "$@" \
    >"$out_file" 2>&1
}

# ---------------------------------------------------------------------------
# 1. Registration is accepted, and the server issues coordination authority
#    for a provider whose contract declares it.
#
#    This is the exact assertion the fake Runtime Host could never make: it
#    answered every request identically, so the five days cursor could not
#    launch looked the same as the days it could.
# ---------------------------------------------------------------------------
for provider in cursor claude codex opencode; do
  response="$(register "$provider")" || fail "$provider registration was rejected"
  token="$(printf '%s' "$response" | json_field coordination_token)"
  [[ -n "$token" ]] || fail "$provider: Runtime Host issued no coordination token; every managed launcher hard-bails on this"
  run_id="$(printf '%s' "$response" | json_field run_id)"
  [[ -n "$run_id" ]] || fail "$provider: registration returned no run identity"
  echo "ok: $provider registration issues coordination authority"
done

# ---------------------------------------------------------------------------
# 2. The server can refuse coordination authority without implying that the
#    provider has no managed launch path. Antigravity's current contract keeps
#    launch/control support separate from this coordination policy.
# ---------------------------------------------------------------------------
agy_response="$(register antigravity)" || fail "antigravity registration failed outright"
agy_token="$(printf '%s' "$agy_response" | json_field coordination_token)"
[[ -z "$agy_token" ]] || fail "antigravity coordination policy unexpectedly issued coordination authority"
echo "ok: Antigravity coordination policy refuses authority (managed launch remains a separate capability)"

# ---------------------------------------------------------------------------
# 3. A real `longhouse cursor` launch against the real server, under a real
#    PTY, with a scripted provider binary.
# ---------------------------------------------------------------------------
cat > "$BIN_DIR/cursor-agent" <<'PY'
#!/usr/bin/env python3
import json
import os
import subprocess
import sys
import tty
import uuid

conversation_id = "00000000-0000-0000-0000-000000000001"

if sys.argv[1:2] == ["create-chat"]:
    if os.environ.get("LONGHOUSE_FAKE_CURSOR_CREATE_FAIL") == "1":
        print("scripted create-chat failure", file=sys.stderr)
        raise SystemExit(9)
    print(conversation_id)
    raise SystemExit(0)

print("CURSOR_LIFECYCLE_PTY_OK", flush=True)
import pathlib
import time

session_id = os.environ.get("LONGHOUSE_MANAGED_SESSION_ID") if os.environ.get("LIFECYCLE_PREVIOUS_RELEASE_DIR") else None
if not session_id:
    assert "LONGHOUSE_MANAGED_SESSION_ID" not in os.environ
    assert "LONGHOUSE_RUN_ID" not in os.environ
    home = pathlib.Path(os.environ.get("LONGHOUSE_HOME") or (pathlib.Path.home() / ".longhouse"))
    owner = home / "managed-local/conversation-locks/owners/cursor" / f"{os.getpid()}.json"
    for _ in range(250):
        if owner.is_file():
            break
        time.sleep(0.01)
    session_id = json.loads(owner.read_text())["session_id"]
print("LONGHOUSE_FAKE_SESSION_ID=" + session_id, flush=True)
if os.environ.get("LONGHOUSE_FAKE_CURSOR_CONTROL") != "1":
    import time

    time.sleep(1)
    raise SystemExit(int(os.environ.get("LONGHOUSE_FAKE_CURSOR_EXIT", "0")))


def lifecycle(event, generation_id=None):
    payload = {
        "conversation_id": conversation_id,
        "cwd": os.getcwd(),
    }
    if generation_id:
        payload["generation_id"] = generation_id
    subprocess.run(
        ["longhouse-engine", "cursor-lifecycle-hook", event],
        input=json.dumps(payload),
        text=True,
        stdout=subprocess.DEVNULL,
        check=True,
    )


lifecycle("sessionStart")
tty.setraw(sys.stdin.fileno())
generation_id = None
buffer = bytearray()
while True:
    value = os.read(sys.stdin.fileno(), 1)
    if not value:
        break
    if value == b"\x03":
        lifecycle("stop", generation_id)
        continue
    if value == b"\x1b":
        continue
    if value in {b"\r", b"\n"}:
        generation_id = str(uuid.uuid4())
        lifecycle("beforeSubmitPrompt", generation_id)
        buffer.clear()
        continue
    buffer.extend(value)
PY
chmod 755 "$BIN_DIR/cursor-agent"

export PATH="$BIN_DIR:/usr/bin:/bin:/usr/sbin:/sbin"
# The Codex protocol fake uses the same pinned Python environment as the real
# Runtime Host. Keep the provider executable self-contained on PATH while
# avoiding a second dependency installation inside this smoke.
cat > "$BIN_DIR/python3" <<EOF
#!/bin/sh
exec "$ROOT_DIR/server/.venv/bin/python" "\$@"
EOF
chmod 755 "$BIN_DIR/python3"

LONGHOUSE_DEVICE_TOKEN="$DEVICE_TOKEN" "$BIN_DIR/longhouse" auth --url "$BASE_URL" >/dev/null
[[ -f "$HOME_DIR/.longhouse/machine/device-token" ]] || fail "device token was not stored"

launch_out="$TEST_ROOT/cursor-launch.out"
set +e
run_launch_bounded "$launch_out" 90 \
  "$BIN_DIR/longhouse" cursor --verbose --cwd "$HOME_DIR" --cursor-bin "$BIN_DIR/cursor-agent"
launch_status=$?
set -e
if [[ "$launch_status" != "0" ]]; then
  echo "--- launch output ---" >&2
  cat "$launch_out" >&2
  fail "longhouse cursor exited $launch_status against a real Runtime Host"
fi
grep -q 'CURSOR_LIFECYCLE_PTY_OK' "$launch_out" || fail "the scripted provider never ran under the PTY"
cursor_session_id="$(sed -n 's/^Longhouse Cursor session: \([0-9a-f-]*\).*/\1/p' "$launch_out" | tail -1 | tr -d '\r')"
[[ -n "$cursor_session_id" ]] || fail "successful Cursor launch did not print its session identity"
cursor_launch_state="$(launch_attempt_state "$cursor_session_id")"
[[ "$cursor_launch_state" == "adopted" ]] \
  || fail "successful Cursor launch recorded $cursor_launch_state instead of adopted"
echo "ok: longhouse cursor launched against a real Runtime Host"

# Registration is not launch success. Fail the first irreversible provider
# action after registration and prove the launch attempt becomes failed rather
# than remaining a durable session that claims it launched.
failed_launch_out="$TEST_ROOT/cursor-start-failed.out"
set +e
LONGHOUSE_FAKE_CURSOR_CREATE_FAIL=1 run_launch_bounded "$failed_launch_out" 90 \
  "$BIN_DIR/longhouse" cursor --verbose --cwd "$HOME_DIR" --cursor-bin "$BIN_DIR/cursor-agent"
failed_launch_status=$?
set -e
[[ "$failed_launch_status" != "0" ]] || fail "scripted Cursor startup failure returned success"
failed_session_id="$(sed -n 's/^Longhouse Cursor session: \([0-9a-f-]*\).*/\1/p' "$failed_launch_out" | tail -1 | tr -d '\r')"
[[ -n "$failed_session_id" ]] || fail "failed Cursor launch did not print its registered session identity"
failed_launch_state="$(launch_attempt_state "$failed_session_id")"
[[ "$failed_launch_state" == "failed" ]] \
  || fail "failed Cursor startup recorded $failed_launch_state instead of failed"
echo "ok: provider startup failure aborts the registered launch"

# The resume leg of coordination authority, per provider, against the real
# server. This is the assertion the outage needed: `longhouse cursor --resume`
# calls this endpoint and hard-bails on anything but a token, and the endpoint
# gates on the same provider contract that was wrong.
for provider in cursor claude codex opencode; do
  session_id="$(register "$provider" | json_field session_id)"
  code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
    "$BASE_URL/api/agents/sessions/$session_id/coordination-token" \
    -H "X-Agents-Token: $DEVICE_TOKEN")"
  [[ "$code" == "200" ]] \
    || fail "$provider resume-path coordination token returned $code; `longhouse $provider --resume` would refuse to start"
  echo "ok: $provider resume path issues coordination authority"
done

agy_resume="$(register antigravity | json_field session_id)"
code="$(curl -s -o /dev/null -w '%{http_code}' -X POST \
  "$BASE_URL/api/agents/sessions/$agy_resume/coordination-token" \
  -H "X-Agents-Token: $DEVICE_TOKEN")"
[[ "$code" == "409" ]] \
  || fail "Antigravity coordination-disabled resume returned $code, expected 409 from the policy gate"
echo "ok: resume path refuses Antigravity coordination authority by policy (409)"

# ---------------------------------------------------------------------------
# 3b. Claude launches for real too. Its prerequisite (`claude auth status
#     --json` reporting loggedIn) is cheap to script, so there is no reason to
#     leave the highest-traffic provider proven only at the HTTP layer.
#
#     Codex and OpenCode follow below with protocol-faithful local servers.
# ---------------------------------------------------------------------------
cat > "$BIN_DIR/claude" <<'PY'
#!/usr/bin/env python3
import datetime
import json
import os
import pathlib
import signal
import subprocess
import sys
import threading
import time
import uuid

if sys.argv[1:2] == ["auth"]:
    print('{"loggedIn": true}')
    raise SystemExit(0)
if sys.argv[1:2] == ["--version"]:
    # 2.1.287 and later load Longhouse's mod; earlier ones keep the channel.
    print(os.environ.get("LONGHOUSE_FAKE_CLAUDE_VERSION", "2.1.296 (Claude Code)"))
    raise SystemExit(0)

print("CLAUDE_LIFECYCLE_PTY_OK", flush=True)
mcp_path = pathlib.Path(sys.argv[sys.argv.index("--mcp-config") + 1])
mcp = json.loads(mcp_path.read_text())["mcpServers"]["longhouse-channel"]
# The compatibility lane also runs this fake under the previous release.
if "--session-id" in mcp["args"]:
    for key in ("LONGHOUSE_MANAGED_SESSION_ID", "LONGHOUSE_MANAGED_PROVIDER", "LONGHOUSE_CHANNEL_SESSION_ID", "LONGHOUSE_PROVIDER_SESSION_ID", "LONGHOUSE_RUN_ID"):
        assert key not in os.environ, key
    managed_id = mcp["args"][mcp["args"].index("--session-id") + 1]
    provider_session_id = mcp["args"][mcp["args"].index("--provider-session-id") + 1]
elif os.environ.get("LIFECYCLE_PREVIOUS_RELEASE_DIR"):
    managed_id = os.environ["LONGHOUSE_MANAGED_SESSION_ID"]
    provider_session_id = os.environ["LONGHOUSE_PROVIDER_SESSION_ID"]
else:
    raise AssertionError("Claude launcher did not scope identity to MCP")
print("LONGHOUSE_FAKE_SESSION_ID=" + managed_id, flush=True)
if os.environ.get("LONGHOUSE_FAKE_CLAUDE_CONTROL") != "1":
    raise SystemExit(int(os.environ.get("LONGHOUSE_FAKE_CLAUDE_EXIT", "0")))

bridge_env = os.environ.copy()
bridge_env.update(mcp.get("env") or mcp.get("environment") or {})
bridge_env["LONGHOUSE_CHANNEL_PARENT_PID"] = str(os.getpid())
bridge = subprocess.Popen(
    [mcp["command"], *mcp.get("args", [])],
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.DEVNULL,
    text=True,
    bufsize=1,
    env=bridge_env,
)
bridge.stdin.write(json.dumps({
    "jsonrpc": "2.0",
    "id": 1,
    "method": "initialize",
    "params": {
        "protocolVersion": "2025-11-25",
        "capabilities": {},
        "clientInfo": {"name": "lifecycle-fake", "version": "1"},
    },
}) + "\n")
bridge.stdin.flush()
json.loads(bridge.stdout.readline())
bridge.stdin.write('{"jsonrpc":"2.0","method":"notifications/initialized"}\n')
bridge.stdin.flush()

running = threading.Event()
running.set()
transcript = pathlib.Path.home() / ".claude/projects/lifecycle" / f"{provider_session_id}.jsonl"
transcript.parent.mkdir(parents=True, exist_ok=True)


def record_notifications():
    for line in bridge.stdout:
        message = json.loads(line)
        if message.get("method") != "notifications/claude/channel":
            continue
        content = message["params"]["content"]
        wrapped = (
            '<channel source="longhouse-channel" from="session-owner">\n'
            + content
            + "\n</channel>"
        )
        event = {
            "parentUuid": None,
            "isSidechain": False,
            "userType": "external",
            "cwd": os.getcwd(),
            "sessionId": provider_session_id,
            "version": "lifecycle-fake",
            "type": "user",
            "message": {"role": "user", "content": wrapped},
            "uuid": str(uuid.uuid4()),
            "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
        }
        with transcript.open("a") as output:
            output.write(json.dumps(event) + "\n")
            output.flush()
            os.fsync(output.fileno())


def record_user_turn(content, origin):
    event = {
        "parentUuid": None,
        "isSidechain": False,
        "userType": "external",
        "cwd": os.getcwd(),
        "sessionId": provider_session_id,
        "version": "lifecycle-fake",
        "type": "user",
        "origin": origin,
        "message": {"role": "user", "content": content},
        "uuid": str(uuid.uuid4()),
        "timestamp": datetime.datetime.now(datetime.timezone.utc).isoformat(),
    }
    with transcript.open("a") as output:
        output.write(json.dumps(event) + "\n")
        output.flush()
        os.fsync(output.fileno())


def run_mod(plugin_dir):
    """Do what Longhouse's mod does inside Claude Code, against the real engine.

    The launcher shipped the mod and set its environment; the mod runs the
    engine's watcher, claims each owner input, submits it as the user's own
    words (recorded as Claude Code records a mod's asUser prompt) and reports
    each step. There is no running turn to abort.
    """

    assert (pathlib.Path(plugin_dir) / "hooks/register.js").is_file(), plugin_dir
    engine = os.environ["LONGHOUSE_OWNER_INPUT_ENGINE"]
    session = os.environ.get("LONGHOUSE_CHANNEL_SESSION_ID", provider_session_id)

    def owner_input(*args):
        return subprocess.run([engine, "claude-owner-input", *args, "--session", session], check=False)

    watcher = subprocess.Popen(
        [engine, "claude-owner-input", "watch", "--session", session],
        stdout=subprocess.PIPE,
        text=True,
    )
    for line in watcher.stdout:
        item = json.loads(line)
        if item.get("state") != "pending" or owner_input("claim", "--id", item["id"]).returncode != 0:
            continue
        if item["kind"] == "send":
            record_user_turn(item["text"], {"kind": "plugin", "name": "longhouse", "asUser": True})
            owner_input("ack", "--id", item["id"], "--state", "submitted")
            owner_input("ack", "--id", item["id"], "--state", "delivered", "--turn-id", str(uuid.uuid4()))
        else:
            owner_input("ack", "--id", item["id"], "--state", "no_turn")


threading.Thread(target=record_notifications, daemon=True).start()
if "--plugin-dir" in sys.argv:
    threading.Thread(target=run_mod, args=(sys.argv[sys.argv.index("--plugin-dir") + 1],), daemon=True).start()
signal.signal(signal.SIGINT, lambda *_: None)
signal.signal(signal.SIGTERM, lambda *_: running.clear())
while running.is_set():
    time.sleep(0.05)

bridge.stdin.close()
bridge.terminate()
bridge.wait(timeout=5)
PY
chmod 755 "$BIN_DIR/claude"


# Fill the actual authenticated observation bucket. A real launcher and the
# machine's link must retain admission while these background posts are refused.
SMOKE_API_URL="$BASE_URL" SMOKE_DEVICE_TOKEN="$DEVICE_TOKEN" SMOKE_SESSION_ID="$cursor_session_id" \
  "$ROOT_DIR/server/.venv/bin/python" - <<'PY'
import datetime
import json
import os
import time

import httpx
from websockets.sync.client import connect

started = time.monotonic()
session_id = os.environ["SMOKE_SESSION_ID"]
observation = {
    "runtime_key": f"cursor:{session_id}",
    "session_id": session_id,
    "provider": "cursor",
    "source": "cursor_helm",
    "kind": "phase_signal",
    "phase": "thinking",
    "payload": {},
}


def post_with_backpressure(client, path, body, budget_s=60.0):
    """POST, treating 503 + Retry-After as the server's backpressure signal.

    The Runtime Host answers a catalog write that outlasts its 2 s deadline with
    503 catalog_unavailable and a Retry-After; the Machine Agent's shipper keeps
    the event and retries after that pause (engine/src/shipping/client.rs,
    engine/src/outbox.rs). A disk stall on the CI guest produces exactly that
    answer, so a client that treats it as fatal is flaky by construction. Only
    503 with Retry-After is retried, and only within a budget; every other
    status, and a 503 that outlasts the budget, is returned to the caller.
    """
    deadline = time.monotonic() + budget_s
    while True:
        response = client.post(path, json=body)
        retry_after = response.headers.get("retry-after")
        if response.status_code != 503 or retry_after is None or time.monotonic() >= deadline:
            return response
        try:
            pause = min(max(float(retry_after), 0.1), 5.0)
        except ValueError:
            return response
        time.sleep(pause)


limit = int(os.environ.get("AGENTS_RATE_LIMIT_MAX_REQUESTS", "600"))
if limit <= 0:
    raise SystemExit("lifecycle smoke requires observation rate limiting")
with httpx.Client(
    base_url=os.environ["SMOKE_API_URL"],
    headers={"X-Agents-Token": os.environ["SMOKE_DEVICE_TOKEN"]},
    timeout=10,
) as client:
    for index in range(limit + 1):
        observation["occurred_at"] = datetime.datetime.now(datetime.timezone.utc).isoformat()
        observation["dedupe_key"] = f"lifecycle-admission-{index}"
        response = post_with_backpressure(client, "/api/agents/runtime/events/batch", {"events": [observation]})
        if response.status_code == 429:
            break
        if response.status_code != 200:
            raise SystemExit(f"observation flood returned HTTP {response.status_code}: {response.text}")
    else:
        raise SystemExit("authenticated observation flood was not limited")
# A machine whose observations are refused must still be able to connect: an HTTP
# 429 here would raise before the WebSocket opens.
link = os.environ["SMOKE_API_URL"].replace("http", "ws", 1) + "/api/agents/control/ws"
with connect(link, additional_headers={"X-Agents-Token": os.environ["SMOKE_DEVICE_TOKEN"]}):
    pass
print(json.dumps({"observation_status": 429, "connected": True, "elapsed_s": round(time.monotonic() - started, 3)}))
PY
claude_out="$TEST_ROOT/claude-launch.out"
set +e
run_launch_bounded "$claude_out" 90 \
  "$BIN_DIR/longhouse" claude --cwd "$HOME_DIR" --claude-bin "$BIN_DIR/claude"
claude_status=$?
set -e
if [[ "$claude_status" != "0" ]]; then
  echo "--- claude launch output ---" >&2
  cat "$claude_out" >&2
  fail "longhouse claude exited $claude_status against a real Runtime Host"
fi
grep -q 'CLAUDE_LIFECYCLE_PTY_OK' "$claude_out" || fail "the scripted claude never ran under the PTY"
echo "ok: longhouse claude launched against a real Runtime Host"
claude_session_id="$(sed -n 's/^LONGHOUSE_FAKE_SESSION_ID=\([0-9a-f-]*\).*/\1/p' "$claude_out" | tail -1 | tr -d '\r')"
[[ -n "$claude_session_id" ]] || fail "Claude launch did not expose its owned session identity"
[[ "$(launch_attempt_state "$claude_session_id")" == "adopted" ]] \
  || fail "observation saturation prevented the native Claude launch from confirming registration"
echo "ok: authenticated observation saturation preserves native launch registration and the machine link"

# ---------------------------------------------------------------------------
# 3c. Codex launches through the actual native app-server bridge. This fake
#     implements the WebSocket JSON-RPC startup contract used by stock Codex:
#     initialize, initialized, and thread/start. It stays alive until the real
#     `longhouse codex stop` path tears down the bridge and provider process.
# ---------------------------------------------------------------------------
cat > "$BIN_DIR/codex" <<'PY'
#!/usr/bin/env python3
import json
import os
import sys

from websockets.sync.server import serve

if os.environ.get("LONGHOUSE_FAKE_CODEX_START_FAIL") == "1":
    print("scripted Codex app-server startup failure", file=sys.stderr, flush=True)
    raise SystemExit(9)

if "app-server" not in sys.argv[1:]:
    print("unexpected fake codex args: " + json.dumps(sys.argv[1:]), file=sys.stderr)
    raise SystemExit(2)


def handle(websocket):
    for raw in websocket:
        message = json.loads(raw)
        method = message.get("method")
        request_id = message.get("id")
        if method == "initialized":
            continue
        if method == "initialize":
            result = {
                "platformFamily": "unix",
                "platformOs": "macos",
                "userAgent": "longhouse-lifecycle-fake/1.0",
            }
        elif method == "thread/start":
            result = {"thread": {"id": "thr_lifecycle_fake"}}
        elif method == "turn/start":
            result = {
                "turn": {
                    "id": "turn_lifecycle_fake",
                    "status": "inProgress",
                    "items": [],
                }
            }
        elif method == "turn/interrupt":
            result = {}
        else:
            result = {}
        if request_id is not None:
            websocket.send(json.dumps({"id": request_id, "result": result}))
        if method == "turn/start":
            websocket.send(json.dumps({
                "method": "turn/started",
                "params": {
                    "threadId": "thr_lifecycle_fake",
                    "turn": result["turn"],
                },
            }))
        elif method == "turn/interrupt":
            websocket.send(json.dumps({
                "method": "turn/completed",
                "params": {
                    "threadId": "thr_lifecycle_fake",
                    "turn": {
                        "id": "turn_lifecycle_fake",
                        "status": "interrupted",
                        "items": [],
                    },
                },
            }))


server = serve(handle, "127.0.0.1", 0)
port = server.socket.getsockname()[1]
print(f"listening on: ws://127.0.0.1:{port}", file=sys.stderr, flush=True)
server.serve_forever()
PY
chmod 755 "$BIN_DIR/codex"

codex_out="$TEST_ROOT/codex-launch.out"
"$BIN_DIR/longhouse" codex --no-attach --cwd "$HOME_DIR" --codex-bin "$BIN_DIR/codex" \
  >"$codex_out" 2>&1 || {
    cat "$codex_out" >&2
    fail "longhouse codex failed against its protocol-faithful app-server"
  }
grep -q 'Managed Codex ready' "$codex_out" || fail "Codex facade did not report readiness"
codex_session_id="$(latest_launch_session_id)"
[[ -n "$codex_session_id" ]] || fail "successful Codex launch did not record its session identity"
[[ "$(launch_attempt_state "$codex_session_id")" == "adopted" ]] \
  || fail "successful Codex launch was not adopted"
"$BIN_DIR/longhouse" codex stop --session-id "$codex_session_id" \
  || fail "Codex launch could not be torn down through the real facade"
echo "ok: longhouse codex launched and stopped against a WebSocket app-server"

set +e
LONGHOUSE_FAKE_CODEX_START_FAIL=1 \
  "$BIN_DIR/longhouse" codex --no-attach --cwd "$HOME_DIR" --codex-bin "$BIN_DIR/codex" \
  >"$TEST_ROOT/codex-start-failed.out" 2>&1
codex_failed_status=$?
set -e
[[ "$codex_failed_status" != "0" ]] || fail "scripted Codex startup failure returned success"
codex_failed_session_id="$(latest_launch_session_id)"
[[ "$(launch_attempt_state "$codex_failed_session_id")" == "failed" ]] \
  || fail "failed Codex startup did not abort its launch transaction"
echo "ok: Codex app-server startup failure aborts the registered launch"

# ---------------------------------------------------------------------------
# 3d. OpenCode launches through its native HTTP bridge. The fake speaks the
#     authenticated health and session-creation surface used during startup.
# ---------------------------------------------------------------------------
cat > "$BIN_DIR/opencode" <<'PY'
#!/usr/bin/env python3
import base64
import http.server
import json
import os
import pathlib
import signal
import sys
import time
import uuid
from urllib.parse import urlparse

if os.environ.get("LONGHOUSE_FAKE_OPENCODE_START_FAIL") == "1":
    print("scripted OpenCode server startup failure", flush=True)
    raise SystemExit(9)

if not sys.argv[1:] or sys.argv[1] != "serve":
    print("unexpected fake opencode args: " + json.dumps(sys.argv[1:]), file=sys.stderr)
    raise SystemExit(2)

username = os.environ.get("OPENCODE_SERVER_USERNAME", "opencode")
password = os.environ.get("OPENCODE_SERVER_PASSWORD", "")
import pathlib
import time

session_id = os.environ.get("LONGHOUSE_MANAGED_SESSION_ID") if os.environ.get("LIFECYCLE_PREVIOUS_RELEASE_DIR") else None
if not session_id:
    assert "LONGHOUSE_MANAGED_SESSION_ID" not in os.environ
    assert "LONGHOUSE_RUN_ID" not in os.environ
    home = pathlib.Path(os.environ.get("LONGHOUSE_HOME") or (pathlib.Path.home() / ".longhouse"))
    owner = home / "managed-local/conversation-locks/owners/opencode" / f"{os.getpid()}.json"
    for _ in range(250):
        if owner.is_file():
            break
        time.sleep(0.01)
    session_id = json.loads(owner.read_text())["session_id"]



def write_runtime_phase():
    outbox = pathlib.Path.home() / ".longhouse/agent/runtime-events-outbox"
    outbox.mkdir(parents=True, exist_ok=True)
    now = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime())
    payload = {
        "runtime_key": f"opencode:{session_id}",
        "session_id": session_id,
        "provider": "opencode",
        "source": "lifecycle_protocol_fake",
        "kind": "phase_signal",
        "phase": "running",
        "occurred_at": now,
        "dedupe_key": f"opencode-lifecycle:{session_id}:{uuid.uuid4()}",
        "payload": {"managed_transport": "opencode_server_bridge"},
    }
    temporary = outbox / f".tmp.{uuid.uuid4()}"
    final = outbox / f"rte.{uuid.uuid4()}.json"
    temporary.write_text(json.dumps(payload))
    temporary.replace(final)


class Handler(http.server.BaseHTTPRequestHandler):
    def log_message(self, *_args):
        return

    def send_json(self, payload, status=200):
        body = json.dumps(payload).encode()
        self.send_response(status)
        self.send_header("content-type", "application/json")
        self.send_header("content-length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def send_empty(self):
        self.send_response(204)
        self.send_header("content-length", "0")
        self.end_headers()

    def authorized(self):
        value = base64.b64encode(f"{username}:{password}".encode()).decode()
        return self.headers.get("authorization") == f"Basic {value}"

    def do_GET(self):
        if not self.authorized():
            self.send_json({"error": "forbidden"}, 403)
        elif urlparse(self.path).path == "/global/health":
            self.send_json({"healthy": True})
        else:
            self.send_json({"error": "not found"}, 404)

    def do_POST(self):
        if not self.authorized():
            self.send_json({"error": "forbidden"}, 403)
        elif urlparse(self.path).path == "/session":
            self.send_json({"id": "ses_lifecycle_fake"})
        elif urlparse(self.path).path == "/session/ses_lifecycle_fake/prompt_async":
            length = int(self.headers.get("content-length") or "0")
            if length:
                self.rfile.read(length)
            write_runtime_phase()
            self.send_empty()
        elif urlparse(self.path).path == "/session/ses_lifecycle_fake/abort":
            self.send_json(True)
        else:
            self.send_json({"error": "not found"}, 404)


server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
signal.signal(signal.SIGTERM, lambda *_args: sys.exit(0))
print(
    f"opencode server listening on http://127.0.0.1:{server.server_address[1]}",
    flush=True,
)
server.serve_forever()
PY
chmod 755 "$BIN_DIR/opencode"

opencode_out="$TEST_ROOT/opencode-launch.out"
"$BIN_DIR/longhouse" opencode --no-attach --cwd "$HOME_DIR" --opencode-bin "$BIN_DIR/opencode" \
  >"$opencode_out" 2>&1 || {
    cat "$opencode_out" >&2
    fail "longhouse opencode failed against its protocol-faithful HTTP server"
  }
grep -q 'Managed OpenCode ready' "$opencode_out" || fail "OpenCode facade did not report readiness"
opencode_session_id="$(latest_launch_session_id)"
[[ -n "$opencode_session_id" ]] || fail "successful OpenCode launch did not record its session identity"
[[ "$(launch_attempt_state "$opencode_session_id")" == "adopted" ]] \
  || fail "successful OpenCode launch was not adopted"
"$BIN_DIR/longhouse" opencode stop --session-id "$opencode_session_id" \
  || fail "OpenCode launch could not be torn down through the real facade"
echo "ok: longhouse opencode launched and stopped against an HTTP server"

set +e
LONGHOUSE_FAKE_OPENCODE_START_FAIL=1 \
  "$BIN_DIR/longhouse" opencode --no-attach --cwd "$HOME_DIR" --opencode-bin "$BIN_DIR/opencode" \
  >"$TEST_ROOT/opencode-start-failed.out" 2>&1
opencode_failed_status=$?
set -e
[[ "$opencode_failed_status" != "0" ]] || fail "scripted OpenCode startup failure returned success"
opencode_failed_session_id="$(sed -n 's/^Longhouse OpenCode session: \([0-9a-f-]*\).*/\1/p' \
  "$TEST_ROOT/opencode-start-failed.out" | tail -1 | tr -d '\r')"
[[ -n "$opencode_failed_session_id" ]] \
  || fail "failed OpenCode startup did not print its exact session identity"
opencode_failed_state="$(launch_attempt_state "$opencode_failed_session_id")"
[[ "$opencode_failed_state" == "failed" ]] \
  || fail "failed OpenCode startup recorded $opencode_failed_state instead of failed"
echo "ok: OpenCode server startup failure aborts its exact registered launch"

# ---------------------------------------------------------------------------
# 3e. Start the real Machine Agent control channel and drive provider control
#     through the Runtime Host. These requests cross browser/API policy,
#     catalog authority, the machine WebSocket, native provider control, and
#     back again before the HTTP response succeeds.
# ---------------------------------------------------------------------------
# The observation flood above left this device token's observation lane at its
# limit for the rest of the server's 60 s window. An older released Machine
# Agent sleeps a throttled observation out inside its outbox pass, and
# a session's terminal written meanwhile waited behind it past the 20 s checks
# below (Release run 47880390448). The lane belongs to the token, so the machine
# pairs again and the control cycle starts on an open one.
DEVICE_TOKEN="$(mint_device_token)"
LONGHOUSE_DEVICE_TOKEN="$DEVICE_TOKEN" "$BIN_DIR/longhouse" auth --url "$BASE_URL" >/dev/null
[[ "$(cat "$HOME_DIR/.longhouse/machine/device-token")" == "$DEVICE_TOKEN" ]] \
  || fail "pairing again did not replace the stored device token"

"$BIN_DIR/longhouse" codex --no-attach --cwd "$HOME_DIR" --codex-bin "$BIN_DIR/codex" \
  >"$TEST_ROOT/codex-control-launch.out" 2>&1 \
  || fail "Codex control-cycle launch failed"
codex_control_session_id="$(latest_launch_session_id)"

"$BIN_DIR/longhouse" opencode --no-attach --cwd "$HOME_DIR" --opencode-bin "$BIN_DIR/opencode" \
  >"$TEST_ROOT/opencode-control-launch.out" 2>&1 \
  || fail "OpenCode control-cycle launch failed"
opencode_control_session_id="$(latest_launch_session_id)"

# Two Claude sessions: current Claude Code, whose owner input goes through
# Longhouse's mod, and one that predates mods, which keeps the channel.
# `$1` is the fake's version, `$2` the session state an earlier launch made;
# sets LAUNCHED_PID and LAUNCHED_STATE (no subshell, so the facade stays this
# shell's child and `fail` stops the script).
launch_claude_control() {
  local version="$1" earlier="$2" state="" pid
  LONGHOUSE_FAKE_CLAUDE_CONTROL=1 LONGHOUSE_FAKE_CLAUDE_VERSION="$version" \
    "$BIN_DIR/longhouse" claude --cwd "$HOME_DIR" --claude-bin "$BIN_DIR/claude" \
    >>"$TEST_ROOT/claude-control-launch.out" 2>&1 &
  pid=$!
  for _ in $(seq 1 100); do
    # Top level only, and only <session>.json: the owner-input queue and
    # sidecars such as <session>.turn-active.json sit beside the state.
    state="$(find "$HOME_DIR/.claude/channels/longhouse/sessions" -maxdepth 1 -name '*.json' ! -name '*.*.json' -type f 2>/dev/null \
      | grep -vxF "${earlier:-/none}" | head -1 || true)"
    if [[ -n "$state" ]] && [[ "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("ready", False))' "$state")" == "True" ]]; then
      break
    fi
    kill -0 "$pid" 2>/dev/null || fail "Claude control-cycle provider ($version) exited before its channel became ready"
    sleep 0.2
  done
  [[ -n "$state" ]] || fail "Claude control-cycle channel state ($version) never appeared"
  LAUNCHED_PID="$pid"
  LAUNCHED_STATE="$state"
}
launch_claude_control "2.1.296 (Claude Code)" ""
CLAUDE_CONTROL_PID="$LAUNCHED_PID"
claude_state="$LAUNCHED_STATE"
claude_control_session_id="$(basename "$claude_state" .json)"
launch_claude_control "2.1.280 (Claude Code)" "$claude_state"
CLAUDE_CHANNEL_PID="$LAUNCHED_PID"
claude_channel_state="$LAUNCHED_STATE"
claude_channel_session_id="$(basename "$claude_channel_state" .json)"

LONGHOUSE_FAKE_CURSOR_CONTROL=1 \
  run_launch_bounded "$TEST_ROOT/cursor-control-launch.out" 120 \
  "$BIN_DIR/longhouse" cursor --verbose --cwd "$HOME_DIR" --cursor-bin "$BIN_DIR/cursor-agent" &
CURSOR_CONTROL_PID=$!
cursor_phase=""
for _ in $(seq 1 100); do
  cursor_phase="$(find "$HOME_DIR/.longhouse/managed-local/cursor-helm" -name '*.phase.json' -type f 2>/dev/null | head -1 || true)"
  if [[ -n "$cursor_phase" ]] && [[ "$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1])).get("phase", ""))' "$cursor_phase")" == "idle" ]]; then
    break
  fi
  kill -0 "$CURSOR_CONTROL_PID" 2>/dev/null || fail "Cursor control-cycle provider exited before its lifecycle hook became ready"
  sleep 0.2
done
[[ -n "$cursor_phase" ]] || fail "Cursor control-cycle phase state never appeared"
cursor_control_session_id="$(basename "$cursor_phase" .phase.json)"

# Console turns: the Machine Agent starts these itself, so they are named in its
# environment (the Helm launches above pass their binaries explicitly). Each is a
# scripted provider that answers one turn, no model behind it.
mkdir -p "$TEST_ROOT/console-bin"
cat > "$TEST_ROOT/console-bin/claude" <<'PY'
#!/usr/bin/env python3
import json, os, sys, time
args = sys.argv[1:]
if args[:1] == ["auth"]:
    print('{"loggedIn": true}')
    raise SystemExit(0)
if args[:1] == ["--version"]:
    print("2.1.296 (Claude Code)")
    raise SystemExit(0)
session_id = ""
for index, arg in enumerate(args[:-1]):
    if arg in ("--session-id", "--resume"):
        session_id = args[index + 1]

def emit(value):
    print(json.dumps(value), flush=True)

emit({"type": "system", "subtype": "init", "session_id": session_id})
request = json.loads(sys.stdin.readline())
emit({"type": "user", "message": request["message"], "isReplay": True})
# A turn that says nothing for a while, for as long as the test wants one.
while os.path.exists(os.path.expanduser("~/hold-console-turn")):
    time.sleep(0.05)
emit({"type": "assistant", "message": {"role": "assistant", "content": [{"type": "text", "text": "console fake answer"}]}})
emit({"type": "result", "subtype": "success", "is_error": False})
for _ in sys.stdin:
    pass
PY
cat > "$TEST_ROOT/console-bin/codex" <<'PY'
#!/usr/bin/env python3
import json, sys
args = sys.argv[1:]
if args[:1] == ["login"]:
    print("Logged in using ChatGPT")
    raise SystemExit(0)
if args[:1] == ["--version"]:
    print("codex-cli 9.9.9")
    raise SystemExit(0)

def emit(value):
    print(json.dumps(value), flush=True)

turn_count = 0
for line in sys.stdin:
    msg = json.loads(line)
    method = msg.get("method")
    if method == "initialize":
        emit({"id": msg["id"], "result": {"userAgent": "fake/1"}})
    elif method == "config/read":
        emit({"id": msg["id"], "result": {"config": {}, "origins": {}}})
    elif method in ("thread/start", "thread/resume", "thread/fork"):
        emit({"id": msg["id"], "result": {"thread": {"id": "provider-thread", "path": "/tmp/fake-codex-rollout.jsonl"}}})
    elif method == "turn/start":
        turn_count += 1
        turn_id = "provider-turn-" + str(turn_count)
        emit({"id": msg["id"], "result": {"turn": {"id": turn_id, "status": "inProgress"}}})
        emit({"method": "turn/started", "params": {"turn": {"id": turn_id, "status": "inProgress"}}})
        emit({"method": "item/agentMessage/delta", "params": {"itemId": "message-1", "delta": "console fake answer"}})
        emit({"method": "item/completed", "params": {"item": {"id": "message-1", "type": "agentMessage"}}})
        emit({"method": "turn/completed", "params": {"turn": {"id": turn_id, "status": "completed"}}})
    elif method == "thread/backgroundTerminals/list":
        emit({"id": msg["id"], "result": {"data": [], "nextCursor": None}})
PY
chmod 755 "$TEST_ROOT/console-bin/claude" "$TEST_ROOT/console-bin/codex"

# Launch the Machine Agent after both provider bridges exist. Its mandatory
# startup scan then publishes their control leases without depending on the
# slower periodic reconciliation path.
LONGHOUSE_CLAUDE_BIN="$TEST_ROOT/console-bin/claude" LONGHOUSE_CODEX_BIN="$TEST_ROOT/console-bin/codex" \
RUST_LOG=info "$BIN_DIR/longhouse-engine" connect \
  --url "$BASE_URL" \
  --token "$DEVICE_TOKEN" \
  --db "$TEST_ROOT/agent.db" \
  --machine-name "$DEVICE_ID" \
  --fallback-scan-secs 3600 \
  --spool-replay-secs 1 \
  >"$ENGINE_LOG" 2>&1 &
ENGINE_PID=$!
control_connected() {
  curl -fsS -H "X-Agents-Token: $DEVICE_TOKEN" "$BASE_URL/api/agents/machines" 2>/dev/null \
    | python3 -c 'import json, sys
payload = json.load(sys.stdin)
machines = payload.get("machines", [])
raise SystemExit(0 if any(m.get("control_channel_status") == "connected" for m in machines) else 1)'
}
for _ in $(seq 1 100); do
  if control_connected; then
    break
  fi
  kill -0 "$ENGINE_PID" 2>/dev/null || fail "Machine Agent exited before its control channel connected"
  sleep 0.2
done
control_connected || fail "Machine Agent control channel never connected"

codex_send="$(send_live "$codex_control_session_id" 'CODEX_LIFECYCLE_CONTROL')" \
  || fail "Runtime Host failed to send through the Codex bridge"
[[ "$(printf '%s' "$codex_send" | json_field accepted)" == "True" ]] \
  || fail "Runtime Host did not accept the Codex send: $codex_send"
codex_interrupt="$(post_live_action "$codex_control_session_id" interrupt)" \
  || fail "Runtime Host failed to interrupt the Codex bridge"
[[ "$(printf '%s' "$codex_interrupt" | json_field interrupt_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch the Codex interrupt: $codex_interrupt"
"$BIN_DIR/longhouse" codex stop --session-id "$codex_control_session_id" \
  || fail "Codex control-cycle cleanup failed"
wait_for_value "Codex canonical owned run" run_ended 20 \
  canonical_owned_run_state "$codex_control_session_id"
echo "ok: Codex send, interrupt, and canonical owned run reached terminal"

opencode_send="$(send_live "$opencode_control_session_id" 'OPENCODE_LIFECYCLE_CONTROL')" \
  || fail "Runtime Host failed to send through the OpenCode bridge"
[[ "$(printf '%s' "$opencode_send" | json_field accepted)" == "True" ]] \
  || fail "Runtime Host did not accept the OpenCode send: $opencode_send"
opencode_interrupt="$(post_live_action "$opencode_control_session_id" interrupt)" \
  || fail "Runtime Host failed to interrupt the OpenCode bridge"
[[ "$(printf '%s' "$opencode_interrupt" | json_field interrupt_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch the OpenCode interrupt: $opencode_interrupt"
opencode_terminate="$(post_live_action "$opencode_control_session_id" terminate)" \
  || fail "Runtime Host failed to terminate the OpenCode bridge"
[[ "$(printf '%s' "$opencode_terminate" | json_field terminate_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch OpenCode termination: $opencode_terminate"
wait_for_value "OpenCode canonical owned run" run_ended 20 \
  canonical_owned_run_state "$opencode_control_session_id"
echo "ok: OpenCode send, interrupt, terminate, and canonical owned run reached terminal"

# The route the launch recorded and the turn the send opened, per session.
claude_owner_input_route() {
  python3 -c 'import json,sys; r=json.load(open(sys.argv[1])); print(r["path"], r.get("reason") or "-")' \
    "$HOME_DIR/.claude/channels/longhouse/sessions/$1.owner-input/route.json"
}
claude_turn_origin() {
  python3 - "$HOME_DIR/.claude/projects/lifecycle" "$1" <<'CHECK'
import json, pathlib, sys
for path in pathlib.Path(sys.argv[1]).glob("*.jsonl"):
    for line in path.read_text().splitlines():
        try:
            row = json.loads(line)
        except json.JSONDecodeError:
            continue  # a line the writer is still appending
        content = row["message"]["content"]
        if sys.argv[2] in content:
            origin = row.get("origin") or {}
            print("channel" if content.startswith("<channel") else f'{origin.get("kind")}:{origin.get("name")}:{origin.get("asUser")}')
            raise SystemExit(0)
CHECK
}

claude_send="$(send_live "$claude_control_session_id" 'CLAUDE_LIFECYCLE_CONTROL')" \
  || fail "Runtime Host failed to send through the Claude mod"
[[ "$(printf '%s' "$claude_send" | json_field accepted)" == "True" ]] \
  || fail "Runtime Host did not accept the Claude send: $claude_send"
[[ "$(claude_owner_input_route "$claude_control_session_id")" == "claude_mod -" ]] \
  || fail "current Claude Code did not get the mod route: $(claude_owner_input_route "$claude_control_session_id")"
wait_for_value "Claude owner send through the mod" "plugin:longhouse:True" 20 \
  claude_turn_origin CLAUDE_LIFECYCLE_CONTROL
echo "ok: Claude 2.1.296 owner send arrived through the mod as the user's own words"

claude_channel_send="$(send_live "$claude_channel_session_id" 'CLAUDE_LIFECYCLE_CHANNEL')" \
  || fail "Runtime Host failed to send through the Claude channel"
[[ "$(claude_owner_input_route "$claude_channel_session_id")" == "channel claude_code_predates_mods" ]] \
  || fail "Claude Code before mods did not keep the channel: $(claude_owner_input_route "$claude_channel_session_id")"
wait_for_value "Claude owner send through the channel" channel 20 \
  claude_turn_origin CLAUDE_LIFECYCLE_CHANNEL
claude_channel_pid="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["claude_pid"])' "$claude_channel_state")"
kill -TERM "$claude_channel_pid" || fail "could not stop the channel Claude control-cycle provider"
wait "$CLAUDE_CHANNEL_PID" || fail "channel Claude control-cycle facade did not exit cleanly"
CLAUDE_CHANNEL_PID=""
echo "ok: Claude 2.1.280 owner send kept the channel and said why"
claude_interrupt="$(post_live_action "$claude_control_session_id" interrupt)" \
  || fail "Runtime Host failed to interrupt Claude"
[[ "$(printf '%s' "$claude_interrupt" | json_field interrupt_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch the Claude interrupt: $claude_interrupt"
claude_provider_pid="$(python3 -c 'import json,sys; print(json.load(open(sys.argv[1]))["claude_pid"])' "$claude_state")"
kill -TERM "$claude_provider_pid" || fail "could not stop the Claude control-cycle provider"
wait "$CLAUDE_CONTROL_PID" || fail "Claude control-cycle facade did not exit cleanly"
CLAUDE_CONTROL_PID=""
wait_for_value "Claude canonical owned run" run_ended 20 \
  canonical_owned_run_state "$claude_control_session_id"
echo "ok: Claude send, interrupt, and canonical owned run reached terminal"

cursor_send="$(send_live "$cursor_control_session_id" 'CURSOR_LIFECYCLE_CONTROL')" \
  || fail "Runtime Host failed to send through Cursor Helm"
[[ "$(printf '%s' "$cursor_send" | json_field accepted)" == "True" ]] \
  || fail "Runtime Host did not accept the Cursor send: $cursor_send"
cursor_interrupt="$(post_live_action "$cursor_control_session_id" interrupt)" \
  || fail "Runtime Host failed to interrupt Cursor Helm"
[[ "$(printf '%s' "$cursor_interrupt" | json_field interrupt_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch the Cursor interrupt: $cursor_interrupt"
cursor_terminate="$(post_live_action "$cursor_control_session_id" terminate)" \
  || fail "Runtime Host failed to terminate Cursor Helm"
[[ "$(printf '%s' "$cursor_terminate" | json_field terminate_dispatched)" == "True" ]] \
  || fail "Runtime Host did not dispatch Cursor termination: $cursor_terminate"
set +e
wait "$CURSOR_CONTROL_PID"
cursor_control_status=$?
set -e
CURSOR_CONTROL_PID=""
[[ "$cursor_control_status" == "137" ]] \
  || fail "Cursor terminate returned unexpected facade status $cursor_control_status"
wait_for_value "Cursor canonical owned run" run_ended 20 \
  canonical_owned_run_state "$cursor_control_session_id"
echo "ok: Cursor send, interrupt, terminate, and canonical owned run reached terminal"

# ---------------------------------------------------------------------------
# 3e. Console turns. The Runtime Host creates a Console session on this machine
#     and starts a turn; the Machine Agent runs the scripted provider and the
#     Runtime Host must see the turn reach `completed`. This is the path a user
#     takes from the web app, and the one an engine a release behind must keep.
# ---------------------------------------------------------------------------
console_turn() {
  local provider="$1"
  DEVICE_ID="$DEVICE_ID" BASE_URL="$BASE_URL" DEVICE_TOKEN="$DEVICE_TOKEN" HOME_DIR="$HOME_DIR" TEST_ROOT="$TEST_ROOT" \
    python3 - "$provider" <<'PY' || return 1
import json, os, pathlib, sqlite3, sys, time, urllib.error, urllib.request, uuid

provider = sys.argv[1]
base, token = os.environ["BASE_URL"], os.environ["DEVICE_TOKEN"]

def call(method, path, body=None):
    request = urllib.request.Request(
        base + path, method=method, data=json.dumps(body).encode() if body is not None else None,
        headers={"X-Agents-Token": token, "content-type": "application/json"},
    )
    try:
        with urllib.request.urlopen(request, timeout=40) as response:
            return response.status, json.loads(response.read() or b"{}")
    except urllib.error.HTTPError as error:
        return error.code, {"detail": error.read().decode()[:600]}

deadline = time.monotonic() + 90
while True:
    status, created = call("POST", "/api/agents/sessions", {
        "device_id": os.environ["DEVICE_ID"], "provider": provider, "cwd": os.environ["HOME_DIR"],
    })
    if status == 201:
        break
    # The Machine Agent advertises its Console capability a moment after it connects.
    if status == 409 and time.monotonic() < deadline:
        time.sleep(0.5)
        continue
    sys.exit(f"{provider}: Console session create returned {status}: {created}")
session_id, request_id = created["session_id"], str(uuid.uuid4())
message = {"message": "CONSOLE_COMPAT_TURN", "client_request_id": request_id}
root, hold = pathlib.Path(os.environ["TEST_ROOT"]), pathlib.Path(os.environ["HOME_DIR"], "hold-console-turn")

def held_while_vouched():
    """Let a silent turn finish once the machine has told the host it is running."""
    with sqlite3.connect(f"file:{root}/longhouse.db?mode=ro", uri=True) as catalog:
        query = "SELECT 1 FROM live_session_state WHERE session_id = ? AND activity_asserted_at IS NOT NULL"
        if catalog.execute(query, (session_id,)).fetchone():
            (root / "held-session").write_text(session_id)
            hold.unlink()

# Releases up to v0.1.126 tell the host another way.
if provider == "claude" and not os.environ.get("LIFECYCLE_PREVIOUS_RELEASE_DIR"):
    hold.touch()
deadline = time.monotonic() + 60
while True:
    status, turn = call("POST", f"/api/agents/sessions/{session_id}/turns", message)
    if hold.exists():
        held_while_vouched()
    if status == 202 and turn.get("state") == "completed":
        print(f"{provider}: Console turn {turn.get('turn_id')} completed")
        break
    if status != 202 or turn.get("state") in {"failed", "cancelled"} or time.monotonic() > deadline:
        sys.exit(f"{provider}: Console turn did not complete: {status} {turn}")
    time.sleep(0.25)
PY
}
for console_provider in claude codex; do
  console_turn "$console_provider" || fail "$console_provider Console turn did not complete through the Runtime Host"
  echo "ok: $console_provider Console turn started through the Runtime Host and completed"
done

# ---------------------------------------------------------------------------
# 4. A non-zero provider exit propagates rather than being swallowed.
# ---------------------------------------------------------------------------
set +e
LONGHOUSE_FAKE_CURSOR_EXIT=7 run_launch_bounded "$TEST_ROOT/cursor-exit.out" 90 \
  "$BIN_DIR/longhouse" cursor --cwd "$HOME_DIR" --cursor-bin "$BIN_DIR/cursor-agent"
cursor_exit=$?
set -e
[[ "$cursor_exit" == "7" ]] || fail "provider exit code was $cursor_exit, expected 7"
echo "ok: provider exit code propagates"

# The other half of `held_while_vouched`. It is this late because a session is
# vouched for until its process has gone unseen for `VOUCH_TOLERANCE`.
if [[ -z "${LIFECYCLE_PREVIOUS_RELEASE_DIR:-}" ]]; then
  wait_for_value "The ended Console session's vouch" no 30 vouched_for "$(cat "$TEST_ROOT/held-session")"
  echo "ok: the host was told a session was running, and then that it was not"
fi

# ---------------------------------------------------------------------------
# 5. The Runtime Host misbehaves and the agent still opens.
#
#    Sections 1-4 assert stage outcomes against a Runtime Host that only ever
#    succeeds, which is the same blind spot this file was written to close one
#    layer down: a counterpart that cannot fail cannot prove failure is
#    survivable. Launch confirmation stayed fatal in all five launchers behind
#    green CI, so a single lost response on a bookkeeping POST meant Longhouse
#    refused to open the user's agent at all.
#
#    Every case below asserts one invariant instead of a stage result: the user
#    typed `longhouse <provider>` and got a running agent. Nothing Longhouse
#    does after the provider is spawned may take that away.
# ---------------------------------------------------------------------------
start_fault_proxy() {
  local path="$1" mode="$2" count="$3" log="$4" port_file="$4.port" fault_port="" attempt
  # The proxy binds port 0 itself and reports the port it holds. Probing for a
  # free port and handing it over released it first, and with four fault
  # matrices starting proxies at once two of them could draw the same one.
  rm -f "$port_file"
  python3 "$ROOT_DIR/scripts/ci/runtime-host-fault-proxy.py" \
    --listen "127.0.0.1:0" \
    --port-file "$port_file" \
    --target "127.0.0.1:$PORT" \
    --fault-path "$path" \
    --fault-mode "$mode" \
    --fault-count "$count" \
    >"$log" 2>&1 &
  FAULT_PROXY_PID=$!
  for attempt in $(seq 1 60); do
    if [[ -s "$port_file" ]]; then
      fault_port="$(cat "$port_file")"
      break
    fi
    if ! kill -0 "$FAULT_PROXY_PID" 2>/dev/null; then break; fi
    sleep 0.1
  done
  if [[ -z "$fault_port" ]]; then
    cat "$log" >&2 || true
    fail "fault proxy never reported its listening port"
  fi
  FAULT_URL="http://127.0.0.1:$fault_port"
  # /api/health does not match any fault path, so a healthy answer here proves
  # the proxy relays cleanly before the launch depends on it.
  for attempt in $(seq 1 60); do
    if curl -fsS -o /dev/null "$FAULT_URL/api/health" 2>/dev/null; then return 0; fi
    if ! kill -0 "$FAULT_PROXY_PID" 2>/dev/null; then break; fi
    sleep 0.2
  done
  cat "$log" >&2 || true
  fail "fault proxy never relayed to the Runtime Host"
}

stop_fault_proxy() {
  stop_child "$FAULT_PROXY_PID" "fault proxy"
  FAULT_PROXY_PID=""
}

provider_ready_marker() {
  case "$1" in
    cursor) printf 'CURSOR_LIFECYCLE_PTY_OK' ;;
    claude) printf 'CLAUDE_LIFECYCLE_PTY_OK' ;;
    codex) printf 'Managed Codex ready' ;;
    opencode) printf 'Managed OpenCode ready' ;;
    *) fail "no readiness marker for $1" ;;
  esac
}

launch_through_fault() {
  local provider="$1" out_file="$2"
  case "$provider" in
    cursor)
      run_launch_bounded "$out_file" 90 "$BIN_DIR/longhouse" cursor \
        --cwd "$HOME_DIR" --cursor-bin "$BIN_DIR/cursor-agent" --url "$FAULT_URL"
      ;;
    claude)
      run_launch_bounded "$out_file" 90 "$BIN_DIR/longhouse" claude \
        --cwd "$HOME_DIR" --claude-bin "$BIN_DIR/claude" --url "$FAULT_URL"
      ;;
    codex)
      "$BIN_DIR/longhouse" codex --no-attach \
        --cwd "$HOME_DIR" --codex-bin "$BIN_DIR/codex" --url "$FAULT_URL" \
        >"$out_file" 2>&1
      ;;
    opencode)
      "$BIN_DIR/longhouse" opencode --no-attach \
        --cwd "$HOME_DIR" --opencode-bin "$BIN_DIR/opencode" --url "$FAULT_URL" \
        >"$out_file" 2>&1
      ;;
    *) fail "no fault launch recipe for $provider" ;;
  esac
}

# The exact session this launch registered. The fault matrix runs providers
# concurrently, so "the newest launch attempt" may belong to another provider.
launched_session_id() {
  local provider="$1" out_file="$2" pattern
  case "$provider" in
    # The scripted provider echoes the session recorded for its PID.
    cursor | claude) pattern='s/^LONGHOUSE_FAKE_SESSION_ID=\([0-9a-f-]*\).*/\1/p' ;;
    codex | opencode) pattern="s/^Attach: longhouse $provider attach --session-id \([0-9a-f-]*\).*/\1/p" ;;
    *) fail "no session identity recipe for $1" ;;
  esac
  sed -n "$pattern" "$out_file" | tail -1 | tr -d '\r'
}

# The detached providers leave a bridge and a provider process behind. Their
# session identity comes from the launcher's own attach hint rather than the
# database, because a degraded launch never reaches the database at all.
teardown_faulted_launch() {
  local provider="$1" out_file="$2" session_id
  case "$provider" in
    codex | opencode)
      session_id="$(sed -n "s/^Attach: longhouse $provider attach --session-id \([0-9a-f-]*\).*/\1/p" \
        "$out_file" | tail -1 | tr -d '\r')"
      [[ -n "$session_id" ]] || fail "$provider launch under fault printed no session identity to tear down"
      "$BIN_DIR/longhouse" "$provider" stop --session-id "$session_id" >/dev/null 2>&1 \
        || fail "$provider launch under fault could not be torn down"
      ;;
  esac
}

# provider, faulted path, fault mode, fault budget, optional expected durable state
assert_opens_under_fault() {
  local provider="$1" path="$2" mode="$3" count="$4" expected_state="${5:-}"
  local slug out_file status state session_id
  slug="$(printf '%s-%s-%s' "$provider" "${path##*/}" "$mode" | tr -c 'a-zA-Z0-9._-' '_')"
  out_file="$TEST_ROOT/fault-$slug.out"

  start_fault_proxy "$path" "$mode" "$count" "$TEST_ROOT/fault-proxy-$slug.log"
  set +e
  launch_through_fault "$provider" "$out_file"
  status=$?
  set -e
  stop_fault_proxy

  if [[ "$status" != "0" ]]; then
    echo "--- $provider launch with $mode on $path ---" >&2
    cat "$out_file" >&2
    fail "$provider exited $status when the Runtime Host answered $mode on $path"
  fi
  grep -q "$(provider_ready_marker "$provider")" "$out_file" \
    || fail "$provider never started when the Runtime Host answered $mode on $path"

  if [[ -n "$expected_state" ]]; then
    session_id="$(launched_session_id "$provider" "$out_file")"
    [[ -n "$session_id" ]] || fail "$provider launch under $mode printed no session identity"
    state="$(launch_attempt_state "$session_id")"
    [[ "$state" == "$expected_state" ]] \
      || fail "$provider: durable launch state was $state, expected $expected_state under $mode"
  fi

  teardown_faulted_launch "$provider" "$out_file"
}

# One provider's whole fault matrix, run in its own subshell. Providers run
# concurrently (the control cycle in 3e already shares this Runtime Host and
# HOME across all four); cases within one provider stay serial, so no two
# launches of the same provider overlap. Each case owns its proxy, port, log,
# and output file, and reads back the exact session it launched.
fault_matrix() {
  local provider="$1"
  trap 'stop_fault_proxy' EXIT
  # The Runtime Host is unreachable for the call, so nothing is committed.
  assert_opens_under_fault "$provider" launch-outcome status:503 0
  # The write commits and only the response is lost. This is the exact incident
  # this lane exists for: the durable launch is adopted while the launcher was
  # told the call failed, and killing the provider there loses a live session
  # that the Runtime Host already believes in.
  assert_opens_under_fault "$provider" launch-outcome forward-status:503 0 adopted
  # A transport failure after the request was processed, rather than a status.
  assert_opens_under_fault "$provider" launch-outcome forward-reset 0
  # No answer at all, so the launcher's own timeout decides.
  assert_opens_under_fault "$provider" launch-outcome hang 0
  echo "ok: $provider opens through every launch-outcome fault"

  if [[ "$provider" == "opencode" ]]; then
    # A foreground registration can commit after its response deadline. If the
    # provider then fails before readiness, the replay can also lose its
    # response; the abort must still settle the exact client-minted session
    # rather than pass because the state lookup is empty or leave a late
    # registration pending.
    local late_out="$TEST_ROOT/opencode-late-registration-start-failed.out"
    local late_status late_session_id
    start_fault_proxy managed-local/this-device forward-status:503 2 \
      "$TEST_ROOT/fault-proxy-opencode-late-registration.log"
    set +e
    LONGHOUSE_FAKE_OPENCODE_START_FAIL=1 launch_through_fault opencode "$late_out"
    late_status=$?
    set -e
    stop_fault_proxy
    [[ "$late_status" != "0" ]] \
      || fail "OpenCode startup failure after late registration returned success"
    late_session_id="$(sed -n 's/^Longhouse OpenCode session: \([0-9a-f-]*\).*/\1/p' \
      "$late_out" | tail -1 | tr -d '\r')"
    [[ -n "$late_session_id" ]] \
      || fail "late OpenCode startup failure did not print its exact session identity"
    wait_for_value "late OpenCode startup abort" failed 20 \
      launch_attempt_state "$late_session_id"
    echo "ok: OpenCode aborts an accepted registration after both responses are lost"
  fi

  # Registration degradation has its own recovery path; assert it against the
  # same invariant so both stages are one guarantee rather than two.
  assert_opens_under_fault "$provider" managed-local/this-device status:503 1
  echo "ok: $provider opens when registration is refused"
}

if [[ -n "${LIFECYCLE_PREVIOUS_RELEASE_DIR:-}" ]]; then
  echo "managed launch lifecycle smoke passed (engine-compat: previous release, fault matrix skipped)"
  exit 0
fi

fault_matrix_started=$SECONDS
for provider in cursor claude codex opencode; do
  ( fault_matrix "$provider" ) &
  FAULT_WORKER_PIDS+=("$!")
done
fault_matrix_failures=0
for worker in "${FAULT_WORKER_PIDS[@]}"; do
  wait "$worker" || fault_matrix_failures=$((fault_matrix_failures + 1))
done
FAULT_WORKER_PIDS=()
((fault_matrix_failures == 0)) \
  || fail "$fault_matrix_failures provider fault matrices failed; each reason is printed above"
echo "ok: every provider fault matrix passed in $((SECONDS - fault_matrix_started))s"

echo "managed launch lifecycle smoke passed"
