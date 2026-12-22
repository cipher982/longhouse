#!/usr/bin/env bash
set -euo pipefail

if ! python3 "$(dirname "${BASH_SOURCE[0]}")/../qa/test_boundary.py"; then
  echo "Native harnesses run on the wisp runner. Use make menubar-harness MODE=test." >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
PKG_PATH="$ROOT/desktop/LonghouseMenuBarHarness"
XCODE_HARNESS_PATH="$PKG_PATH/XcodeHarness"
RUN_ID="${LONGHOUSE_MENUBAR_RUN_ID:-$(date -u +%Y%m%dT%H%M%SZ)-$$}"
ARTIFACT_DIR="${LONGHOUSE_MENUBAR_ARTIFACT_DIR:-$ROOT/artifacts/menubar-harness/$RUN_ID}"
BUILD_DIR="$ARTIFACT_DIR/swift-build"
mkdir -p "$ARTIFACT_DIR" "$BUILD_DIR"
export LONGHOUSE_MENUBAR_ARTIFACT_DIR="$ARTIFACT_DIR"
export LONGHOUSE_MENUBAR_RUN_ID="$RUN_ID"

cmd="${1:-}"
shift || true

usage() {
  local fixture_names
  fixture_names="$(find "$PKG_PATH/Fixtures" -maxdepth 1 -name '*.json' -print | sed 's#.*/##' | sed 's#\\.json$##' | sort | sed 's/^/  /')"
  cat <<'EOF'
Usage (inside the bench VM; from a workstation run make menubar-harness MODE=<mode>):
  scripts/qa/menubar-harness.sh test
  scripts/qa/menubar-harness.sh render-fixtures
  scripts/qa/menubar-harness.sh render-trust-states
  scripts/qa/menubar-harness.sh smoke [fixture-name]
  scripts/qa/menubar-harness.sh xcuitest

Fixtures:
EOF
  printf '%s\n' "$fixture_names"
}

require_tool() {
  local name="$1"
  if ! command -v "$name" >/dev/null 2>&1; then
    echo "missing required tool: $name" >&2
    exit 2
  fi
}

remove_path() {
  local path="$1"
  python3 - "$path" <<'PY'
import os
import shutil
import stat
import sys
from pathlib import Path

path = Path(sys.argv[1])
if not path.exists():
    raise SystemExit(0)

def onerror(func, target, _exc_info):
    try:
        os.chmod(target, stat.S_IRUSR | stat.S_IWUSR | stat.S_IXUSR)
    except OSError:
        pass
    func(target)

if path.is_dir() and not path.is_symlink():
    shutil.rmtree(path, onerror=onerror)
else:
    path.unlink()
PY
}

fixture_path() {
  local name="${1:-}"
  if [[ ! "$name" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ || "$name" == *..* ]]; then
    echo "invalid fixture name: $name" >&2
    return 2
  fi
  local path="$PKG_PATH/Fixtures/${name}.json"
  if [[ ! -f "$path" ]]; then
    echo "unknown fixture: $name" >&2
    return 2
  fi
  printf '%s\n' "$path"
}

render_offscreen() {
  local snapshot_bin="$1"
  local output_png="$2"
  shift 2
  "$snapshot_bin" "$@" --output "$output_png" >/dev/null
  verify_png_has_visible_content "$output_png"
  echo "$output_png"
}

run_owned_swift_product() (
  local product="$1"
  shift
  local pid=""
  local pgid=""
  local command_status=0

  cleanup_swift_product() {
    if [[ -n "$pid" ]]; then
      stop_owned_process "$pid" "$pgid"
      pid=""
      pgid=""
    fi
  }
  trap cleanup_swift_product EXIT
  trap 'cleanup_swift_product; exit 143' INT TERM

  start_owned_process swift run \
    --package-path "$PKG_PATH" \
    --scratch-path "$BUILD_DIR" \
    "$product" "$@"
  pid="$OWNED_PID"
  pgid="$OWNED_PGID"
  wait "$pid" || command_status=$?
  cleanup_swift_product
  trap - EXIT INT TERM
  return "$command_status"
)

app_exec() {
  run_owned_swift_product LonghouseMenuBarHarnessApp "$@"
}

menubar_exec() {
  run_owned_swift_product LonghouseMenuBarHarnessMenuBar "$@"
}

build_product_binary() {
  local product="$1"
  local build_log="$ARTIFACT_DIR/swift-build.log"
  if ! swift build \
    --package-path "$PKG_PATH" \
    --scratch-path "$BUILD_DIR" \
    --configuration debug \
    --product "$product" >"$build_log" 2>&1; then
    cat "$build_log" >&2
    return 1
  fi
  local bin_dir
  if ! bin_dir="$(swift build \
    --package-path "$PKG_PATH" \
    --scratch-path "$BUILD_DIR" \
    --configuration debug \
    --show-bin-path 2>>"$build_log")"; then
    cat "$build_log" >&2
    return 1
  fi
  local binary="$bin_dir/$product"
  if [[ ! -x "$binary" ]]; then
    echo "built binary not found: $binary" >&2
    return 1
  fi
  printf '%s\n' "$binary"
}

verify_png_has_visible_content() {
  local png_path="$1"
  swift - "$png_path" <<'SWIFT'
import AppKit
import Foundation

let pngPath = CommandLine.arguments[1]
let thresholdPercent = 5.0

guard let data = try? Data(contentsOf: URL(fileURLWithPath: pngPath)),
      let rep = NSBitmapImageRep(data: data) else {
    fputs("Failed to load PNG for validation: \(pngPath)\n", stderr)
    exit(1)
}

let width = rep.pixelsWide
let height = rep.pixelsHigh
guard width > 0, height > 0 else {
    fputs("Invalid PNG dimensions for validation: \(pngPath)\n", stderr)
    exit(1)
}

var darkPixels = 0
for y in 0..<height {
    for x in 0..<width {
        guard let color = rep.colorAt(x: x, y: y) else {
            continue
        }
        let rgb = color.usingColorSpace(.deviceRGB) ?? color
        let alpha = rgb.alphaComponent
        let red = rgb.redComponent * 255.0
        let green = rgb.greenComponent * 255.0
        let blue = rgb.blueComponent * 255.0
        if alpha > 0.01 && (red < 220.0 || green < 220.0 || blue < 220.0) {
            darkPixels += 1
        }
    }
}

let totalPixels = Double(width * height)
let darkPercent = (Double(darkPixels) / totalPixels) * 100.0
if darkPercent < thresholdPercent {
    fputs(
        String(
            format: "PNG appears blank or near-blank (dark pixel rate %.2f%% < %.2f%%): %@\n",
            darkPercent,
            thresholdPercent,
            pngPath
        ),
        stderr
    )
    exit(1)
}
SWIFT
}

SELF_PGID="$(ps -o pgid= -p "$$" | tr -d ' ')"

start_owned_process() {
  local command="$1"
  shift
  python3 - "$command" "$@" <<'PY' &
import os
import sys

os.setsid()
os.execvp(sys.argv[1], sys.argv[1:])
PY
  OWNED_PID=$!
  # Python has not necessarily reached setsid() when the shell returns from &.
  # Wait for the child's own group instead of rejecting its inherited group.
  local attempt
  for attempt in $(seq 1 100); do
    OWNED_PGID="$(ps -o pgid= -p "$OWNED_PID" | tr -d ' ')" || true
    [[ "$OWNED_PGID" == "$OWNED_PID" ]] && break
    kill -0 "$OWNED_PID" >/dev/null 2>&1 || break
    sleep 0.01
  done
  if [[ "$OWNED_PGID" != "$OWNED_PID" || "$OWNED_PGID" == "$SELF_PGID" ]]; then
    echo "failed to allocate an owned process group for $command" >&2
    kill "$OWNED_PID" >/dev/null 2>&1 || true
    wait "$OWNED_PID" >/dev/null 2>&1 || true
    return 1
  fi
}

stop_owned_process() {
  local pid="${1:-}"
  local pgid="${2:-}"
  if [[ ! "$pid" =~ ^[0-9]+$ || ! "$pgid" =~ ^[0-9]+$ || "$pgid" == "$SELF_PGID" ]]; then
    return 0
  fi

  local actual_pgid=""
  actual_pgid="$(ps -o pgid= -p "$pid" | tr -d ' ')" || true
  if [[ "$actual_pgid" == "$pgid" ]] || kill -0 -- "-$pgid" >/dev/null 2>&1; then
    kill -TERM -- "-$pgid" >/dev/null 2>&1 || true
    sleep 0.2
    kill -KILL -- "-$pgid" >/dev/null 2>&1 || true
  elif kill -0 "$pid" >/dev/null 2>&1; then
    kill -TERM "$pid" >/dev/null 2>&1 || true
  fi
  wait "$pid" >/dev/null 2>&1 || true
}

xcode_ui_exec() (
  # Generated beside project.yml (the gitignored home for it): XcodeGen writes
  # the local package path (`..`) relative to the project file, so a project
  # generated under the artifact directory points at no Package.swift.
  local project_path="$XCODE_HARNESS_PATH/LonghouseMenuBarHarnessXcode.xcodeproj"
  local result_bundle="$ARTIFACT_DIR/LonghouseMenuBarWindowHost.xcresult"
  local log_path="$ARTIFACT_DIR/xcuitest.log"
  local pid=""
  local pgid=""
  local command_status=0
  require_tool xcodegen
  require_tool xcodebuild
  remove_path "$result_bundle"
  xcodegen \
    --spec "$XCODE_HARNESS_PATH/project.yml" \
    --project-root "$XCODE_HARNESS_PATH" \
    --project "$XCODE_HARNESS_PATH" \
    >/dev/null

  cleanup_xcode() {
    if [[ -n "$pid" ]]; then
      stop_owned_process "$pid" "$pgid"
      pid=""
      pgid=""
    fi
  }
  trap cleanup_xcode EXIT
  trap 'cleanup_xcode; exit 143' INT TERM

  start_owned_process xcodebuild \
    -project "$project_path" \
    -scheme LonghouseMenuBarWindowHost \
    -destination 'platform=macOS' \
    -derivedDataPath "$ARTIFACT_DIR/derived-data" \
    -resultBundlePath "$result_bundle" \
    test >"$log_path" 2>&1
  pid="$OWNED_PID"
  pgid="$OWNED_PGID"
  wait "$pid" || command_status=$?
  cat "$log_path"
  cleanup_xcode
  trap - EXIT INT TERM
  return "$command_status"
)

SMOKE_ACTIONS="refresh,connect,chooseProjects,repair,openStorageSettings,showDetails,openLonghouse,searchHistory,openLogs,copyDiagnostics,revealApp"

verify_action_log() {
  local log_path="$1"
  local label="$2"
  python3 - "$log_path" "$label" <<'PY'
import json
import sys
from pathlib import Path

log_path = Path(sys.argv[1])
label = sys.argv[2]
expected = {
    "refresh",
    "connect",
    "chooseProjects",
    "repair",
    "openStorageSettings",
    "showDetails",
    "openLonghouse",
    "searchHistory",
    "openLogs",
    "copyDiagnostics",
    "revealApp",
}

if not log_path.exists():
    raise SystemExit(f"{label}: missing action log at {log_path}")

seen = set()
for line in log_path.read_text().splitlines():
    if not line.strip():
        continue
    seen.add(json.loads(line)["action"])

missing = sorted(expected - seen)
if missing:
    raise SystemExit(f"{label}: missing actions {', '.join(missing)}")

print(f"{label}: ok ({len(seen)} actions)")
PY
}

run_smoke_shell() {
  local label="$1"
  local fixture="$2"
  local log_path="$3"
  shift 3
  rm -f "$log_path"
  set +e
  "$@" \
    --input "$(fixture_path "$fixture")" \
    --action-log "$log_path" \
    --effect-mode log-only \
    --exercise-actions "$SMOKE_ACTIONS" \
    --quit-after 1.5
  local command_status=$?
  set -e

  # SwiftUI harness shells can exit via SIGTERM when NSApplication terminates itself.
  if [[ $command_status -ne 0 && $command_status -ne 143 ]]; then
    return "$command_status"
  fi

  verify_action_log "$log_path" "$label"
}

case "$cmd" in
  test)
    swift test --package-path "$PKG_PATH" --scratch-path "$BUILD_DIR"
    ;;
  render-fixtures)
    # Offscreen through the Snapshot product, every fixture in both
    # appearances. The bench runner is a launch daemon outside the logged-in
    # GUI session, so it cannot open or capture windows.
    snapshot_bin="$(build_product_binary LonghouseMenuBarHarnessSnapshot)"
    while IFS= read -r fixture_json; do
      fixture_name="$(basename "$fixture_json" .json)"
      for appearance in dark light; do
        render_offscreen "$snapshot_bin" "$ARTIFACT_DIR/${fixture_name}-${appearance}.png" \
          --input "$fixture_json" --appearance "$appearance"
      done
    done < <(find "$PKG_PATH/Fixtures" -maxdepth 1 -name '*.json' -print | sort)
    # The setup window, with sample data (SetupSamples.swift).
    for screen in welcome found read address approve projects projects-ticked projects-empty syncing synced waiting failed; do
      for appearance in dark light; do
        render_offscreen "$snapshot_bin" "$ARTIFACT_DIR/setup-${screen}-${appearance}.png" \
          --setup-screen "$screen" --appearance "$appearance"
      done
    done
    ;;
  render-trust-states)
    # What the panel says when it cannot read this Mac. Driven by a real
    # failing command rather than a fixture: a fixture always loads.
    snapshot_bin="$(build_product_binary LonghouseMenuBarHarnessSnapshot)"
    for appearance in dark light; do
      render_offscreen "$snapshot_bin" "$ARTIFACT_DIR/trust-never-loaded-${appearance}.png" \
        --health-exec "$ARTIFACT_DIR/nonexistent-local-health" --health-arg --json \
        --appearance "$appearance"
    done
    ;;
  smoke)
    fixture="${1:-healthy}"
    run_smoke_shell "window" "$fixture" "$ARTIFACT_DIR/window-smoke-actions.jsonl" app_exec
    run_smoke_shell "menubar" "$fixture" "$ARTIFACT_DIR/menubar-smoke-actions.jsonl" menubar_exec
    ;;
  xcuitest)
    xcode_ui_exec
    ;;
  *)
    usage
    exit 2
    ;;
esac
