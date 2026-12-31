#!/usr/bin/env bash
set -euo pipefail

TMP_DIR="$(mktemp -d -t longhouse-readme-serve-XXXXXX)"
SERVER_PID=""
DEMO_PID=""

cleanup() {
  if [[ -n "$SERVER_PID" ]]; then
    kill "$SERVER_PID" >/dev/null 2>&1 || true
    wait "$SERVER_PID" >/dev/null 2>&1 || true
  fi
  if [[ -n "$DEMO_PID" ]]; then
    kill "$DEMO_PID" >/dev/null 2>&1 || true
    wait "$DEMO_PID" >/dev/null 2>&1 || true
  fi
  rm -rf "$TMP_DIR"
}
trap cleanup EXIT INT TERM

PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"

SERVER_BIN="${LONGHOUSE_SERVER_BIN:-longhouse-server}"
if ! command -v "$SERVER_BIN" >/dev/null 2>&1 && [[ ! -x "$SERVER_BIN" ]]; then
  echo "readme-serve-health-smoke: server binary not found: $SERVER_BIN" >&2
  exit 1
fi

unset DATABASE_URL
AUTH_DISABLED=1 LONGHOUSE_DATA_DIR="$TMP_DIR/local" LLM_DISABLED=1 "$SERVER_BIN" serve --host 127.0.0.1 --port "$PORT" &
SERVER_PID="$!"

for _ in $(seq 1 20); do
  if curl -sf "http://127.0.0.1:$PORT/api/health" >/dev/null; then
    break
  fi
  sleep 1
done

curl -sf "http://127.0.0.1:$PORT/api/health" |
  python3 -c 'import json,sys; p=json.load(sys.stdin); assert p.get("status") == "healthy", p'

DEMO_PORT="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"

LONGHOUSE_DATA_DIR="$TMP_DIR/demo" LLM_DISABLED=1 \
  "$SERVER_BIN" serve --demo --host 127.0.0.1 --port "$DEMO_PORT" >"$TMP_DIR/demo.log" 2>&1 &
DEMO_PID="$!"

for _ in $(seq 1 20); do
  if curl -sf "http://127.0.0.1:$DEMO_PORT/api/health" >/dev/null; then
    break
  fi
  sleep 1
done

curl -sf "http://127.0.0.1:$DEMO_PORT/api/health" |
  python3 -c 'import json,sys; p=json.load(sys.stdin); assert p.get("status") in ("healthy", "degraded"), p'
curl -sf "http://127.0.0.1:$DEMO_PORT/api/agents/sessions?limit=10" |
  python3 -c 'import json,sys; p=json.load(sys.stdin); sessions=p.get("sessions") or []; assert sessions, p'

# The public terminal trial promises a specific searchable sample.
curl -fsS "http://127.0.0.1:$DEMO_PORT/api/agents/sessions?query=sliding-window&limit=1" |
  python3 -c '
import json, sys
session, = json.load(sys.stdin)["sessions"]
assert session["environment"] == "demo"
assert session["id"] == "10000000-0000-4000-8000-000000000002"
assert session["title"] == "Tighten sliding-window rate limiter on auth routes"
'
