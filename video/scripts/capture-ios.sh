#!/usr/bin/env bash
# Run from the repository root on the Mac bench. Only our new device is touched.
set -euo pipefail
out="${BENCH_OUT:-$PWD/artifacts/film-ios}"
mkdir -p "$out"
export SIM_OUT_DIR="$out"
template="$(xcrun simctl list devices available -j | python3 -c '
import json, sys
devices = [d for group in json.load(sys.stdin)["devices"].values() for d in group
           if "iPhone" in d.get("deviceTypeIdentifier", "") and d["state"] == "Shutdown"]
print(devices[0]["udid"])')"
SIM_UDID="$(xcrun simctl clone "$template" "Film-$$")"
export SIM_UDID
cleanup() {
  xcrun simctl shutdown "$SIM_UDID" || true
  xcrun simctl delete "$SIM_UDID"
}
trap cleanup EXIT
trap 'exit 1' INT TERM
scripts/ops/sim.sh boot
scripts/ops/sim.sh build
scripts/ops/sim.sh install
xcrun simctl status_bar "$SIM_UDID" override --time "9:41" --batteryLevel 100 --wifiBars 3 --cellularBars 4
for shot in dark light checkout; do
  theme="$shot"
  fixture=marketing-inventory
  if [[ "$shot" == checkout ]]; then
    theme=light
    fixture=marketing-checkout
  fi
  for count in 3 4 5; do
    name="$shot-$count"
    probe="$(mktemp "$out/$name.XXXXXX")"
    SIMCTL_CHILD_LONGHOUSE_UI_TEST_CHAT_FIXTURE="$fixture" \
    SIMCTL_CHILD_LONGHOUSE_UI_TEST_CHAT_PROBE_PATH="$probe" \
    SIMCTL_CHILD_LONGHOUSE_UI_TEST_CHAT_EVENT_COUNT="$count" \
      xcrun simctl launch --terminate-running-process "$SIM_UDID" ai.longhouse.ios -LONGHOUSE_UI_TEST_APPEARANCE "$theme"
    for _ in {1..100}; do
      if grep -Eq "rows=$count " "$probe" 2>/dev/null; then break; fi
      sleep .2
    done
    # The transcript beacon can fire behind the native restoring overlay.
    # Wait for both the full row count and the overlay fade.
    grep -q "rows=$count " "$probe"
    sleep 3
    xcrun simctl io "$SIM_UDID" screenshot "$out/$name.png"
    xcrun simctl terminate "$SIM_UDID" ai.longhouse.ios
  done
done
