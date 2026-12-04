#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"

set --
# shellcheck disable=SC1091
LONGHOUSE_DOGFOOD_RUNTIME_SOURCE_ONLY=1 source "$ROOT_DIR/scripts/dev/dogfood-runtime.sh"

snapshot="$(mktemp)"
cat >"$snapshot" <<'JSON'
{
  "launch_readiness": {
    "state": "broken",
    "reasons": ["service_machine_name_mismatch"],
    "warnings": ["service_generation_mismatch"]
  },
  "control_channel": {
    "status": "connected",
    "console_blocked_by": null,
    "console_ready_providers": ["claude"]
  }
}
JSON

output="$(print_runtime_readiness_summary "$snapshot")"

require_line() {
  local expected="$1"
  if ! grep -Fq "$expected" <<<"$output"; then
    echo "Expected dogfood launch summary to include: $expected" >&2
    echo "$output" >&2
    exit 1
  fi
}

require_line "launch_readiness.state: broken"
require_line "control_channel_status: connected"
require_line "console_blocked_by: -"
require_line "console_ready_providers: claude"
require_line "launch_readiness.reasons: service_machine_name_mismatch"
require_line "launch_readiness.warnings: service_generation_mismatch"

# The refresh waits until the new Machine Agent is connected and has a heartbeat verdict.
reported() {
  printf '%s' "$1" >"$snapshot"
  machine_agent_reported "$snapshot"
}
reported '{"control_channel":{"status":"connected"},"heartbeat_transport":{"evidence_state":"applied"}}' \
  || { echo "connected + applied should count as reported" >&2; exit 1; }
reported '{"control_channel":{"status":"connected"},"heartbeat_transport":{"evidence_state":"rejected"}}' \
  || { echo "a rejected verdict is still a report" >&2; exit 1; }
if reported '{"control_channel":{"status":"disconnected"},"heartbeat_transport":{"evidence_state":"applied"}}'; then
  echo "disconnected must not count as reported" >&2; exit 1
fi
if reported '{"control_channel":{"status":"connected"},"heartbeat_transport":{"evidence_state":"unknown"}}'; then
  echo "no heartbeat verdict yet must not count as reported" >&2; exit 1
fi
if reported 'not json'; then
  echo "an unreadable snapshot must not count as reported" >&2; exit 1
fi


# Unattended refresh: retry a failed commit only after AUTO_RETRY_SECS; anything else runs.
status_dir="$(mktemp -d)"
AUTO_DIR="$status_dir"
AUTO_RETRY_SECS=7200
auto_should_try aaaa 1000 || { echo "no status yet should try" >&2; exit 1; }
printf '1000 failed aaaa\n' >"$AUTO_DIR/status"
if auto_should_try aaaa 2000; then echo "a commit that just failed must wait" >&2; exit 1; fi
auto_should_try aaaa 8200 || { echo "a failed commit is retried after the backoff" >&2; exit 1; }
auto_should_try bbbb 2000 || { echo "a different commit runs at once" >&2; exit 1; }
printf '1000 ok aaaa\n' >"$AUTO_DIR/status"
auto_should_try aaaa 1001 || { echo "an ok status never blocks" >&2; exit 1; }
printf 'garbage\n' >"$AUTO_DIR/status"
auto_should_try aaaa 1001 || { echo "an unreadable status never blocks" >&2; exit 1; }
rm "$status_dir/status" && rmdir "$status_dir"

# The LaunchAgent plist is valid XML, escapes its values and runs auto-run from its own worktree.
AUTO_DIR="/tmp/a&b dir"
plist="$(auto_plist "/Users/x/git/zerg/longhouse" "/opt/bin:/usr/bin")"
python3 - "$plist" <<'PY'
import plistlib, sys
p = plistlib.loads(sys.argv[1].encode())
assert p["Label"] == "ai.longhouse.dogfood-autorefresh", p
assert p["StartInterval"] == 900 and p["RunAtLoad"] is True, p
assert p["EnvironmentVariables"]["PATH"] == "/opt/bin:/usr/bin", p
assert p["StandardOutPath"] == "/tmp/a&b dir/autorefresh.log", p
boot = p["ProgramArguments"][2]
assert "checkout --quiet --detach --force origin/main" in boot, boot
assert boot.rstrip().endswith('dogfood-runtime.sh" auto-run'), boot
assert "root=/Users/x/git/zerg/longhouse" in boot and "a\\&b\\ dir/checkout" in boot, boot
PY

rm -f "$snapshot"

echo "dogfood-runtime.test.sh: OK"
