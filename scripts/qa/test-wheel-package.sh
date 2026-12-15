#!/usr/bin/env bash
set -euo pipefail

ROOT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")/../.." && pwd)"
SERVER_DIR="$ROOT_DIR/server"
WEB_DIR="$ROOT_DIR/web"

require_cmd() {
  command -v "$1" >/dev/null 2>&1 || {
    echo "Missing required command: $1" >&2
    exit 1
  }
}

require_cmd bun
require_cmd uv
require_cmd python3

echo "🔖 Generating build identity..."
python3 "$ROOT_DIR/scripts/build/generate_build_identity.py"

echo "🏗️  Building frontend dist for wheel packaging..."
(
  cd "$ROOT_DIR"
  bun install --frozen-lockfile --silent
  cd "$WEB_DIR"
  # vite only: `bun run build` adds tsc, which the frontend lane already runs.
  bunx vite build >/dev/null
)

echo "📦 Building Longhouse wheel..."
(
  cd "$SERVER_DIR"
  rm -rf dist
  uv build --wheel >/dev/null
)

echo "🧪 Validating wheel archive..."
python3 "$ROOT_DIR/scripts/qa/check-wheel.py" "$SERVER_DIR"/dist/longhouse-*.whl

# Fresh resolution means the newest dependencies on PyPI, so this step needs the
# network. The CI test container has none (UV_OFFLINE=1): there it is skipped and
# says so, rather than failing on a download it was never allowed to make. Launch
# Gate's install job (ci-fast, with network) runs it for every release candidate.
if [[ "${UV_OFFLINE:-}" == "1" || "${UV_OFFLINE:-}" == "true" ]]; then
  echo "⏭️  Skipping the fresh-install smoke: uv is offline here; run scripts/qa/wheel-fresh-install-smoke.sh where PyPI is reachable"
else
  echo "🧪 Installing the wheel with fresh resolution and checking the installed resources..."
  "$ROOT_DIR/scripts/qa/wheel-fresh-install-smoke.sh" "$SERVER_DIR"/dist/longhouse-*.whl
fi
