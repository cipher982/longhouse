#!/usr/bin/env bash
set -euo pipefail

if ! python3 "$(dirname "${BASH_SOURCE[0]}")/../qa/test_boundary.py"; then
  echo "Native tests run on a macOS bench or hosted runner, not here. Use make test-ios." >&2
  exit 2
fi

PROJECT_PATH="${PROJECT_PATH:-ios/XcodeHarness/LonghouseIOS.xcodeproj}"
DESTINATION="${1:-${IOS_DESTINATION:-}}"

if [[ -z "${DESTINATION}" ]]; then
  echo "usage: run_ios_tests.sh <destination>" >&2
  echo "or set IOS_DESTINATION=platform=iOS Simulator,OS=...,name=..." >&2
  exit 2
fi

DERIVED_DATA_PATH="${IOS_DERIVED_DATA_PATH:-${HOME}/Library/Developer/Xcode/DerivedData/LonghouseIOS-CI}"
# Every xcodebuild below passes -enableCodeCoverage NO. The smoke scheme's test plan
# turned coverage on and the unit scheme did not, so the two schemes built the app
# and widget with different compiler arguments, and each build threw away the
# other's incremental state: every Swift file compiled twice per job (run
# 45691666834). Nothing reads the coverage.
RESULTS_DIR="${IOS_RESULTS_DIR:-}"
IOS_TEST_SCHEMES="${IOS_TEST_SCHEMES:-Longhouse}"
# IOS_TEST_FILTER splits one scheme's tests over VMs: space-separated entries
# `Scheme:only:Id` or `Scheme:skip:Id` (an -only-testing / -skip-testing target or
# class) that apply to that scheme's run. CI gives one lane `skip:X` and another
# `only:X`, so any test outside X runs in the first. Unset runs everything.
IOS_TEST_FILTER="${IOS_TEST_FILTER:-}"

mkdir -p "${DERIVED_DATA_PATH}"

# An entry that is malformed, or names a scheme this run does not build, would
# otherwise be ignored and the run would pass having tested more or less than the
# lane meant.
for entry in ${IOS_TEST_FILTER}; do
  entry_scheme="${entry%%:*}"
  entry_rest="${entry#*:}"
  case " ${IOS_TEST_SCHEMES} " in
    *" ${entry_scheme} "*) ;;
    *)
      echo "IOS_TEST_FILTER entry '${entry}' names a scheme that IOS_TEST_SCHEMES ('${IOS_TEST_SCHEMES}') does not run" >&2
      exit 2
      ;;
  esac
  case "${entry_rest}" in
    only:?* | skip:?*) ;;
    *)
      echo "IOS_TEST_FILTER entry '${entry}' must look like Scheme:only:Id or Scheme:skip:Id" >&2
      exit 2
      ;;
  esac
done

# Elapsed time at each stage: this lane's minutes go to a few long phases (build,
# simulator boot, the UI tests) and the job log shows none of them by name.
stage() { echo "[run_ios_tests] $* (t+${SECONDS}s)"; }

# IOS_PARALLEL_WORKERS simulator clones run the classes of each scheme named in
# IOS_PARALLEL_SCHEMES side by side (xcodebuild hands each clone whole classes).
# Unset, or 1, runs every scheme on the one simulator.
parallel_arguments() {
  case " ${IOS_PARALLEL_SCHEMES:-} " in
    *" $1 "*)
      if [[ "${IOS_PARALLEL_WORKERS:-1}" -gt 1 ]]; then
        printf '%s\n' -parallel-testing-enabled YES -parallel-testing-worker-count "${IOS_PARALLEL_WORKERS}"
      fi
      ;;
  esac
}

# One -only-testing / -skip-testing argument per line for the entries of $1.
filter_arguments() {
  local scheme="$1" entry rest
  for entry in ${IOS_TEST_FILTER}; do
    if [[ "${entry%%:*}" != "${scheme}" ]]; then
      continue
    fi
    rest="${entry#*:}"
    if [[ "${rest%%:*}" == "only" ]]; then
      printf '%s\n' "-only-testing:${rest#*:}"
    else
      printf '%s\n' "-skip-testing:${rest#*:}"
    fi
  done
}

build_for_testing() {
  local settings=()
  # With kept derived data, have the Swift driver say why each file is compiled
  # again, so a build that stops being incremental shows its cause in the log.
  if [[ "${IOS_DERIVED_DATA_KEPT:-}" == "1" ]]; then
    settings+=('OTHER_SWIFT_FLAGS=$(inherited) -driver-show-incremental')
  fi
  xcodebuild \
    -project "${PROJECT_PATH}" \
    -scheme "$1" \
    -destination "${DESTINATION}" \
    -derivedDataPath "${DERIVED_DATA_PATH}" \
    -enableCodeCoverage NO \
    -disableAutomaticPackageResolution \
    ${settings[@]+"${settings[@]}"} \
    build-for-testing
}

build_scheme() {
  local scheme="$1"
  stage "${scheme}: build-for-testing"
  if ! build_for_testing "${scheme}"; then
    # Derived data kept from earlier jobs (IOS_DERIVED_DATA_KEPT, the bench runner) can hold
    # state that breaks a build no clean checkout would. Build once more from nothing; a real
    # compile error fails again, and the clean output is what the next job starts from.
    if [[ "${IOS_DERIVED_DATA_KEPT:-}" != "1" ]]; then
      return 1
    fi
    echo "::warning::${scheme}: build failed in kept derived data; building again from nothing"
    stage "${scheme}: build-for-testing, clean"
    # SourcePackages stays: the packages were resolved before this script, and it builds with
    # automatic resolution off.
    find "${DERIVED_DATA_PATH:?}" -mindepth 1 -maxdepth 1 ! -name SourcePackages -exec rm -rf {} +
    build_for_testing "${scheme}"
  fi
}

# A plain-text list of every test the scheme ran and its result, beside the
# bundle. The bundle needs Xcode to read, so off a Mac (where dispatched runs
# are read) it could not say whether a given test ran; agents dispatched a
# second run to find out. Best effort: a summary that cannot be written never
# fails the run.
write_test_list() {
  local scheme="$1" bundle="$2"
  local json="${RESULTS_DIR}/${scheme}.tests.json" list="${RESULTS_DIR}/${scheme}.tests.txt"
  [[ -d "${bundle}" ]] || return 0
  xcrun xcresulttool get test-results tests --path "${bundle}" --format json >"${json}" 2>/dev/null || return 0
  python3 - "${json}" "${list}" <<'PY' || true
import json
import sys

rows = []


def walk(node, suite):
    if isinstance(node, list):
        for item in node:
            walk(item, suite)
        return
    if not isinstance(node, dict):
        return
    kind = node.get("nodeType")
    name = node.get("name", "?")
    if kind == "Test Case":
        rows.append(f"{node.get('result', '?'):<8} {suite}/{name}")
        return
    walk(node.get("children", []), name if kind == "Test Suite" else suite)


walk(json.load(open(sys.argv[1], encoding="utf-8")).get("testNodes", []), "")
counts = {}
for row in rows:
    counts[row.split()[0]] = counts.get(row.split()[0], 0) + 1
with open(sys.argv[2], "w", encoding="utf-8") as out:
    out.write("".join(line + "\n" for line in sorted(rows)))
print("tests: " + ", ".join(f"{count} {result}" for result, count in sorted(counts.items())) + f" ({sys.argv[2]})")
PY
}

test_scheme() {
  local scheme="$1"
  local result_bundle=""
  local filters=()
  local argument

  if [[ -n "${RESULTS_DIR}" ]]; then
    mkdir -p "${RESULTS_DIR}"
    result_bundle="${RESULTS_DIR}/${scheme}.xcresult"
    rm -rf "${result_bundle}"
  fi

  while IFS= read -r argument; do
    if [[ -n "${argument}" ]]; then
      filters+=("${argument}")
    fi
  done < <(filter_arguments "${scheme}")
  while IFS= read -r argument; do
    if [[ -n "${argument}" ]]; then
      filters+=("${argument}")
    fi
  done < <(parallel_arguments "${scheme}")

  stage "${scheme}: test-without-building ${filters[*]-}"
  # -collect-test-diagnostics never: after a failure xcodebuild otherwise gathers a simulator
  # sysdiagnose, which hung for its full 600 s and pushed a finished run past the job's
  # timeout (run 51965506199), so the failure read as a cancel.
  if [[ -n "${result_bundle}" ]]; then
    local status=0
    xcodebuild \
      -project "${PROJECT_PATH}" \
      -scheme "${scheme}" \
      -destination "${DESTINATION}" \
      -derivedDataPath "${DERIVED_DATA_PATH}" \
      -enableCodeCoverage NO \
      -collect-test-diagnostics never \
      -resultBundlePath "${result_bundle}" \
      ${filters[@]+"${filters[@]}"} \
      test-without-building || status=$?
    write_test_list "${scheme}" "${result_bundle}"
    return "${status}"
  else
    xcodebuild \
      -project "${PROJECT_PATH}" \
      -scheme "${scheme}" \
      -destination "${DESTINATION}" \
      -derivedDataPath "${DERIVED_DATA_PATH}" \
      -enableCodeCoverage NO \
      -collect-test-diagnostics never \
      ${filters[@]+"${filters[@]}"} \
      test-without-building
  fi
}

# Boot the destination simulator before the first scheme's tests, so it stays booted for
# the next: xcodebuild shuts down a simulator it booted itself when its tests end, and the
# next scheme then paid a whole boot and first launch again (about 50 s on the bench Mac,
# run 45695623475). Only a destination named by id; a simulator xcodebuild picks by name is
# left to it. Booting while Xcode compiled slowed the build (run 45691666834), so this runs
# after every scheme is built.
boot_destination() {
  local udid
  udid="$(sed -nE 's/.*(^|,)id=([0-9A-Fa-f-]+).*/\2/p' <<<"${DESTINATION}")"
  if [[ -z "${udid}" ]]; then
    return 0
  fi
  stage "booting simulator ${udid}"
  xcrun simctl bootstatus "${udid}" -b >/dev/null
  # Launchd jobs the simulator runs with disabled (native-test-bootstrap.py sets them on the bench).
  xcrun simctl spawn "${udid}" launchctl print-disabled system | grep "=> disabled" || true
}

echo "Running iOS schemes: ${IOS_TEST_SCHEMES}"
for scheme in ${IOS_TEST_SCHEMES}; do
  build_scheme "${scheme}"
done
boot_destination
for scheme in ${IOS_TEST_SCHEMES}; do
  test_scheme "${scheme}"
  stage "${scheme}: done"
done
