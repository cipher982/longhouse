#!/usr/bin/env bash
# iOS streaming transcript renderer benchmark (make benchmark-ios-transcript).
#
# Question it answers: keep the WKWebView transcript unless a smaller renderer
# proves a material physical-device advantage without giving up transcript
# behavior. It separates three costs: WebKit itself, Longhouse rebuilding and
# sending the whole transcript per update, and what a UIKit renderer would save.
#
# Lanes (IOS_TRANSCRIPT_BENCHMARK_RENDERER): snapshot-webkit is production and
# the baseline; retained-webkit is a mechanical lower bound for whole-DOM
# replacement cost; native-uikit (not built yet) would bound WebContent process
# and bridge cost. A lower bound is never presented as a replacement. Pure
# SwiftUI is not a lane: variable-height lazy stacks, streaming Markdown,
# prepends and document-wide selection confound the comparison.
#
# Budgets are comparison gates, not product latency: discrete interaction app
# work p95 < 50 ms; tap-to-visible p95 < 100 ms; main-thread work during scroll
# < 5 ms/frame; update-to-visible p95 at 20 Hz < 16.7 ms; no main-run-loop stall
# of 250 ms or more; anchor error after append/prepend/resize <= 2 pt; composer
# tap-to-keyboard p95 < 250 ms; no repeated render of an identical revision.
#
# Decision rules: (1) optimize snapshot-webkit first when it misses a budget
# through avoidable Longhouse work; (2) prefer retained-webkit if it meets
# budgets and keeps semantics; (3) consider native-uikit only after parity
# (prose, streaming append, Markdown tables and code, selection and copy,
# VoiceOver order, tool states, media placeholders, sticky bottom, prepend
# without movement, keyboard, Dynamic Type) and at least 25% better cold first
# paint or 30% lower resident memory with no interaction regression; (4) never
# ship a permanent dual renderer.
#
# Measurement rules: simulator runs are smoke only. Publication runs use
# physical devices, 30 cold and 50 warm runs per renderer, and
# IOS_TRANSCRIPT_BENCHMARK_BUILD_MODE=optimized (Debug fixture compiled -O).
# Never pool results across Xcode, OS, build configuration or debugger state.
# Temperature (IOS_TRANSCRIPT_BENCHMARK_TEMPERATURE): uncontrolled is the
# default; warm needs one discarded identical run first; cold needs a
# documented reset protocol. The renderer switch is Debug-only and needs the
# benchmark fixture environment; production never selects it.
# Out of scope: network, server, auth and provider latency.
set -euo pipefail

if ! python3 "$(dirname "${BASH_SOURCE[0]}")/../../scripts/qa/test_boundary.py"; then
  echo "Use make benchmark-ios-transcript to run on the wisp runner." >&2
  exit 2
fi

ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
cd "$ROOT"

renderer="${IOS_TRANSCRIPT_BENCHMARK_RENDERER:-snapshot-webkit}"
temperature="${IOS_TRANSCRIPT_BENCHMARK_TEMPERATURE:-uncontrolled}"
debugger="${IOS_TRANSCRIPT_BENCHMARK_DEBUGGER:-none}"
build_mode="${IOS_TRANSCRIPT_BENCHMARK_BUILD_MODE:-debug}"
timestamp="$(date -u +%Y%m%dT%H%M%SZ)"
xcode_version="$(xcodebuild -version | paste -sd ' ' -)"
output_dir="${IOS_TRANSCRIPT_BENCHMARK_OUTPUT:-$ROOT/artifacts/ios-transcript-benchmark/$timestamp-$renderer}"
derived_data="${IOS_TRANSCRIPT_BENCHMARK_DERIVED_DATA:-$HOME/Library/Developer/Xcode/DerivedData/LonghouseIOS-TranscriptBenchmark}"
destination="${IOS_TRANSCRIPT_BENCHMARK_DESTINATION:-}"
build_settings=()
metadata_settings=()
case "$build_mode" in
  debug)
    build_label="Debug"
    ;;
  optimized)
    build_label="Debug-Optimized"
    build_settings+=(
      SWIFT_OPTIMIZATION_LEVEL=-O
      GCC_OPTIMIZATION_LEVEL=s
      DEBUG_INFORMATION_FORMAT=dwarf
    )
    ;;
  *)
    echo "Unsupported IOS_TRANSCRIPT_BENCHMARK_BUILD_MODE: $build_mode" >&2
    exit 2
    ;;
esac
metadata_settings+=(
  "LONGHOUSE_BENCHMARK_BUILD_CONFIGURATION=$build_label"
  "LONGHOUSE_BENCHMARK_DEBUGGER=$debugger"
  "LONGHOUSE_BENCHMARK_RENDERER=$renderer"
  "LONGHOUSE_BENCHMARK_TEMPERATURE=$temperature"
)

make ios-project

if [[ -z "$destination" ]]; then
  destination="$(python3 scripts/ci/select_ios_simulator.py ios/XcodeHarness/LonghouseIOS.xcodeproj LonghouseChatStress)"
fi

mkdir -p "$output_dir" "$derived_data"
result_bundle="$output_dir/benchmark.xcresult"
console_log="$output_dir/console.log"
rm -rf "$result_bundle"

echo "Transcript renderer benchmark"
echo "  renderer:    $renderer"
echo "  temperature: $temperature"
echo "  build:       $build_label"
echo "  destination: $destination"
echo "  artifacts:   $output_dir"

set +e
xcodebuild \
  -project ios/XcodeHarness/LonghouseIOS.xcodeproj \
  -scheme LonghouseChatStress \
  -destination "$destination" \
  -derivedDataPath "$derived_data" \
  -resultBundlePath "$result_bundle" \
  -only-testing:LonghouseChatStressUITests/TranscriptRendererBenchmarkUITests/testAgentCoreV1 \
  ${build_settings[@]+"${build_settings[@]}"} \
  "${metadata_settings[@]}" \
  test 2>&1 | tee "$console_log"
test_status=${PIPESTATUS[0]}
set -e

if grep -q 'TRANSCRIPT_BENCHMARK_RESULT ' "$console_log"; then
  python3 ios/scripts/extract-transcript-benchmark-result.py \
    "$console_log" \
    "$output_dir/result.json" \
    --set "collectedAtUTC=$timestamp" \
    --set "destination=$destination" \
    --set "xcodeVersion=$xcode_version"
fi

echo "Benchmark artifacts: $output_dir"
exit "$test_status"
