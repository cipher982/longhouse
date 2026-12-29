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

# The LaunchAgent plist is valid XML, escapes its values and runs the bootstrap file.
AUTO_DIR="/tmp/a&b dir"
plist="$(auto_plist "/opt/bin:/usr/bin")"
python3 - "$plist" <<'PY'
import plistlib, sys
p = plistlib.loads(sys.argv[1].encode())
assert p["Label"] == "ai.longhouse.dogfood-autorefresh", p
assert p["StartInterval"] == 60 and p["RunAtLoad"] is True, p
assert p["EnvironmentVariables"]["PATH"] == "/opt/bin:/usr/bin", p
assert p["StandardOutPath"] == "/tmp/a&b dir/autorefresh.log", p
assert p["ProgramArguments"] == ["/bin/bash", "/tmp/a&b dir/bootstrap.sh"], p
PY

unit_root="$(mktemp -d)"
AUTO_DIR="$unit_root/auto dir" AUTO_UNIT_DIR="$unit_root/units"
mkdir -p "$AUTO_DIR" "$AUTO_UNIT_DIR"
auto_systemd_units "/opt/bin:/usr/bin"
grep -Fxq "ExecStart=/bin/bash $AUTO_DIR/bootstrap.sh" "$AUTO_UNIT_DIR/$AUTO_UNIT.service" || { echo "the unit runs the bootstrap file" >&2; exit 1; }
grep -Fxq "OnUnitInactiveSec=60" "$AUTO_UNIT_DIR/$AUTO_UNIT.timer" || { echo "the timer ticks every minute" >&2; exit 1; }

# The bootstrap names the clone's primary checkout, even when written from a worktree.
auto_write_bootstrap
primary="$(dirname "$(git -C "$ROOT_DIR" rev-parse --path-format=absolute --git-common-dir)")"
grep -Fq "root=$(printf %q "$primary"); " "$AUTO_DIR/bootstrap.sh" || { echo "the bootstrap names the primary checkout" >&2; exit 1; }

# A tick runs git only when the host serves another commit or the last look is AUTO_LOOK_MINS old.
mkdir -p "$unit_root/bin" "$unit_root/lh/machine"
echo '{"runtime_url": "https://runtime.test"}' >"$unit_root/lh/machine/state.json"
printf '#!/bin/bash\necho "{\\"build\\": {\\"commit\\": \\"$SERVED\\"}}"\n' >"$unit_root/bin/curl"
printf '#!/bin/bash\necho looked >>"$TICK_LOG"\nexit 1\n' >"$unit_root/bin/git"
chmod +x "$unit_root/bin/curl" "$unit_root/bin/git"
LONGHOUSE_HOME="$unit_root/lh" auto_bootstrap /nowhere >"$AUTO_DIR/bootstrap.sh"
tick_looks() {
  rm -f "$unit_root/ticks"
  SERVED="$1" TICK_LOG="$unit_root/ticks" PATH="$unit_root/bin:$PATH" /bin/bash "$AUTO_DIR/bootstrap.sh" || true
  [[ -f "$unit_root/ticks" ]]
}
tick_looks aaaa || { echo "a first tick looks" >&2; exit 1; }
echo "aaaa bbbb" >"$AUTO_DIR/looked"
if tick_looks aaaa; then echo "a tick just after a look must cost no git" >&2; exit 1; fi
tick_looks cccc || { echo "a newly served commit is looked at at once" >&2; exit 1; }
touch -t 202601010000 "$AUTO_DIR/looked"
tick_looks aaaa || { echo "an old look is repeated, so main's new commits are found" >&2; exit 1; }
rm "$AUTO_DIR/looked"

# auto-run: install the target when it moves, once.
(
  on_ac_power() { return 0; }
  resolve_url() { echo https://runtime.test; }
  served_commit() { echo "$host_serves"; }
  follow_target() { echo "$1 ${2:-none}" >>"$unit_root/asked"; echo "$target"; }
  auto_write_bootstrap() { :; }
  installed_mismatch() { echo "something else is installed"; }
  auto_nothing_ships() { return 1; }
  caffeinate() { shift; "$@"; }
  bash() { echo "$*" >>"$unit_root/installs"; return "$install_status"; }
  installs() { [[ ! -f "$unit_root/installs" ]] || grep -o -- '--sha [a-z0-9]*' "$unit_root/installs" | cut -d' ' -f2 | xargs; }
  expect() { [[ "$2" == "$3" ]] || { echo "$1: expected '$3', got '$2'" >&2; exit 1; }; }
  host_serves=s1 target=s1 install_status=0
  run_auto >/dev/null
  run_auto >/dev/null
  expect "one install per target" "$(installs)" "s1"
  target=e1
  run_auto >/dev/null
  expect "an engine-only commit is installed while the host stays put" "$(installs)" "s1 e1"
  expect "the look is on record" "$(cat "$AUTO_DIR/looked")" "s1 e1"
  target=e2 install_status=1
  run_auto >/dev/null || true
  run_auto >/dev/null
  expect "a failed install waits before its retry" "$(installs)" "s1 e1 e2"
  expect "a failed target is not handled" "$(cat "$AUTO_DIR/handled")" "e1"
  host_serves=s2 target=s2 install_status=0
  run_auto >/dev/null
  expect "a newly served commit is installed" "$(installs)" "s1 e1 e2 s2"
  expect "only the same host carries the earlier choice over" "$(tr '\n' ',' <"$unit_root/asked")" "s1 none,s1 s1,s1 s1,s1 e1,s1 e2,s2 none,"
) || exit 1
rm -f "$AUTO_DIR"/{looked,handled,status}

# The desktop LaunchAgent must use the native CLI even after its Python
# service module is gone. Record launchctl invocations without running it.
(
  HOME="$unit_root" LH="$unit_root/.local/bin/longhouse"
  # A successful bootout can leave the old label busy for one bootstrap.
  launchctl() {
    echo "$*" >> "$unit_root/launches"
    if [[ "$1" == bootstrap ]] && [[ ! -f "$unit_root/busy" ]]; then
      touch "$unit_root/busy"
      return 5
    fi
  }
  install_desktop_agent "https://example.invalid" "$HOME/.claude"
  python3 - "$HOME" <<'PYTHON'
import plistlib, sys
from pathlib import Path
home = Path(sys.argv[1])
plist = plistlib.loads((home / "Library/LaunchAgents/ai.longhouse.app.plist").read_bytes())
argv = plist["ProgramArguments"]
assert argv[argv.index("--health-exec") + 1] == str(home / ".local/bin/longhouse")
assert "local-health" in argv and "--json" in argv and "https://example.invalid" in argv
stop, first, retry = (home / "launches").read_text().splitlines()
assert stop.startswith("bootout ") and first.startswith("bootstrap ") and retry == first
PYTHON
)
(
  # A real bootstrap error must still fail the refresh, with its original status.
  sleep() { :; }
  launchctl() {
    [[ "$1" == bootout ]] && return 0
    echo "still busy" >&2
    return 5
  }
  result=0
  reload_launch_agent gui/1 example test.plist 2>"$unit_root/error" || result=$?
  [[ "$result" == 5 && "$(cat "$unit_root/error")" == 'still busy' ]] || exit 1
  launchctl() {
    [[ "$1" == bootout ]] && return 0
    echo 'invalid' >&2
    echo "$1" >>"$unit_root/attempts"
    return 64
  }
  reload_launch_agent gui/1 example test.plist 2>"$unit_root/error" || result=$?
  [[ "$result" == 64 && "$(cat "$unit_root/error")" == invalid ]] || exit 1
  [[ "$(cat "$unit_root/attempts")" == bootstrap ]] || exit 1
)
# The timer can handle a release without installing anything.
echo 1234567890abcdef >"$AUTO_DIR/handled"
echo "1710000000 ok abcdef123456" >"$AUTO_DIR/status"
echo "aaaaaaaaaaaa bbbbbbbbbbbb" >"$AUTO_DIR/looked"
output="$(
  uname() { echo Linux; }
  systemctl() { return 0; }
  on_ac_power() { return 1; }
  auto_status
)"
require_line "autorefresh paused on battery"
require_line "follows: bbbbbbbbbb (the server runs aaaaaaaaaa)"
require_line "last handled: 1234567890"
require_line "last attempt: ok abcdef1234"
rm -rf "$unit_root"

rm -f "$snapshot"

echo "dogfood-runtime.test.sh: OK"
