#!/usr/bin/env bash
# The guest half of `make engine-compat` (target test-engine-compat): the previous release's `longhouse` and
# `longhouse-engine`, in $LONGHOUSE_PREVIOUS_RELEASE_DIR, against the Runtime Host built from this checkout.
#
#   1. Shipping: a transcript for every launch-tier provider, shipped by the old engine, served by the new server.
#   2. Control: Helm launch, send, interrupt and terminate for each provider, and a Console turn started through the
#      Runtime Host, with the old pair and scripted provider binaries (scripts/ci/managed-launch-lifecycle-smoke.sh).
#
# Both parts always run so one report shows everything that broke. Output for the host, which turns it into the receipt
# (scripts/qa/engine_compat.py): artifacts/engine-compat/shipping.xml and artifacts/engine-compat/lifecycle.log.
set -uo pipefail

ROOT_DIR="$(git rev-parse --show-toplevel)"
PREVIOUS="${LONGHOUSE_PREVIOUS_RELEASE_DIR:?run this through make engine-compat}"
OUT="$ROOT_DIR/artifacts/engine-compat"
mkdir -p "$OUT"
status=0

# Every launch-tier provider's shipping test, selected by name (see SHIPPING_COVERAGE in engine_compat_receipt.py).
SHIPPING_TESTS="TestClaudeShipping or TestCodexShipping or TestOpenCodeSQLiteShipping or TestGeminiShipping or test_every_launch_tier_provider_has_a_shipping_fixture or test_golden_transcript_ships_and_is_served"
(
  cd "$ROOT_DIR/server" &&
    LONGHOUSE_HISTORICAL_MIN_FREE_BYTES=0 LONGHOUSE_HISTORICAL_MIN_FREE_RATIO=0 \
      LONGHOUSE_ENGINE_BIN="$PREVIOUS/longhouse-engine" \
      uv run --extra dev pytest tests/integration/test_shipper_e2e.py -m integration -v -k "$SHIPPING_TESTS" \
      --junitxml="$OUT/shipping.xml"
) || status=1

LIFECYCLE_PREVIOUS_RELEASE_DIR="$PREVIOUS" "$ROOT_DIR/scripts/ci/managed-launch-lifecycle-smoke.sh" 2>&1 | tee "$OUT/lifecycle.log"
[[ "${PIPESTATUS[0]}" == "0" ]] || status=1
exit "$status"
